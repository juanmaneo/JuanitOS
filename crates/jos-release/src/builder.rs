// SPDX-License-Identifier: BSD-3-Clause
//! The build steps: fetch → bins → rootfs → pack → iso.
//!
//! Must run as root on FreeBSD (or JuanitOS): it uses the FreeBSD release
//! tooling — `tar`, `pkg -c`, `makefs` — exactly the way
//! `release/amd64/mkisoimages.sh` and `release/tools/vmimage.subr` do in
//! the FreeBSD source tree. `--dry-run` prints every step and works on any
//! host.

use std::path::{Path, PathBuf};

use anyhow::{anyhow, bail, Context};

use juanitos_core::config::{GlobalConfig, QubeStore};
use juanitos_core::dom0::{self, Dom0Options, Flavor};
use juanitos_core::fsops::FsOps;
use juanitos_core::release::{parse_freebsd_manifest, sha256_file, DistManifest, ReleaseInfo};
use juanitos_core::sys::Runner;
use juanitos_core::template::{self, Recipe, TemplateInstaller};

use crate::mac;
use crate::profile::{Profile, Tarball};
use crate::ventoy;

/// FreeBSD source set, fetched only to build kernel modules.
pub const SRC_SET: &str = "src.txz";
/// Ventoy's GEOM class, shipped on the live ISO.
pub const VENTOY_MODULE: &str = "geom_ventoy";
/// `freebsd/grub`: the GRUB module for Ventoy's direct kernel boot.
pub const GRUB_DIR: &str = "grub";
/// `freebsd/jos_kmsfb`: the code the DRM drivers share, and their build.
pub const KMSFB_DIR: &str = "jos_kmsfb";
/// What the DRM drivers (see [`KMSFB_DIR`]) need of drm-kmod's tarball.
pub const DRM_KMOD_MEMBERS: &[&str] = &[
    "compiler_flags.mk",
    "drivers/gpu/drm/drm_os_freebsd.h",
    "include",
    "kconfig.mk",
    "linuxkpi",
    "linuxkpi_version.mk",
];
/// Where the dom0 keeps its own sources (stage 2 builds from here).
pub const INSTALLED_SOURCE: &str = "/usr/local/src/juanitos";
/// Templates whose image the medium carries (both are FreeBSD's VM
/// image): `jos setup` builds `sys-net` from it with no download in the
/// dom0, which has no network of its own.
pub const SHIPPED_TEMPLATES: &[&str] = &["fbsd15-net", "fbsd15-dev"];

pub struct Builder<'a> {
    pub runner: &'a dyn Runner,
    pub fs: FsOps,
    pub profile: &'a Profile,
    /// Repository root (contains `Cargo.toml`, `release/`).
    pub repo: PathBuf,
    /// Scratch and output directory.
    pub work: PathBuf,
    /// Directory holding the release binaries to ship.
    pub bins: PathBuf,
    /// `jos-firewall.img` unikernel image to ship; built from
    /// `jos-firewall.efi` when not given.
    pub firewall_image: Option<PathBuf>,
    /// `jos-boot.efi` graphical pre-loader to ship; taken from the UEFI
    /// build output when not given.
    pub boot_efi: Option<PathBuf>,
    /// `jos-hv.efi` hypervisor kernel to ship; taken from the UEFI build
    /// output when not given.
    pub hv_efi: Option<PathBuf>,
    /// `jos_ventoy_chain.o` to link into `geom_ventoy.ko`; taken from the
    /// kernel-target build output when not given.
    pub chain_object: Option<PathBuf>,
    /// Root of the running system, where a dom0 rebuilding itself finds
    /// the UEFI artifacts it was installed with and its own `release.toml`
    /// (`/`; tests use a scratch directory).
    pub installed_root: PathBuf,
}

/// Rust target of the UEFI applications.
pub const UEFI_TARGET: &str = "x86_64-unknown-uefi";

/// The UEFI crates live outside the host workspace (they only build for
/// [`UEFI_TARGET`]).
pub const UEFI_CRATES: &[&str] = &["jos-boot", "jos-firewall", "jos-hv"];

/// Rust target of code linked into a kernel module: no SSE, no red zone,
/// the kernel code model.
pub const KERNEL_TARGET: &str = "x86_64-unknown-none";

/// The chain blob reader `geom_ventoy.ko` links in (see [`ventoy`]).
pub const CHAIN_CRATE: &str = "jos-ventoy-chain";

/// rustc flags for [`CHAIN_CRATE`]'s object: absolute relocations as
/// kernel C has them ([`KERNEL_TARGET`] defaults to position-independent
/// code, whose GOT the kernel linker does not build) and no unwind tables.
pub const CHAIN_RUSTFLAGS: &[&str] = &[
    "-C",
    "relocation-model=static",
    "-C",
    "force-unwind-tables=no",
];

impl<'a> Builder<'a> {
    pub fn dist_dir(&self) -> PathBuf {
        self.work.join("dist")
    }
    /// Where `cargo build --target x86_64-unknown-uefi` puts the `.efi`s.
    pub fn uefi_release_dir(&self) -> PathBuf {
        self.repo
            .join("target/uefi")
            .join(UEFI_TARGET)
            .join("release")
    }
    pub fn firewall_image_path(&self) -> PathBuf {
        self.work.join("jos-firewall.img")
    }
    pub fn chain_object_path(&self) -> PathBuf {
        chain_object_in(&self.repo)
    }
    /// An artifact of a target FreeBSD's `rust` lacks (UEFI, kernel) to
    /// ship: the explicit flag, else the one this build produced, else the
    /// one the running system was installed with. The last case is stage
    /// 2: a dom0 rebuilding itself inherits the pre-loader, the firewall
    /// and the chain reader it was installed with rather than dropping them.
    fn stage1_artifact(
        &self,
        explicit: &Option<PathBuf>,
        built: PathBuf,
        installed: &str,
    ) -> Option<PathBuf> {
        explicit.clone().or_else(|| {
            [
                built,
                self.installed_root.join(installed.trim_start_matches('/')),
            ]
            .into_iter()
            .find(|p| p.is_file())
        })
    }
    fn boot_efi(&self) -> Option<PathBuf> {
        self.stage1_artifact(
            &self.boot_efi,
            self.uefi_release_dir().join("jos-boot.efi"),
            dom0::JOS_BOOT_EFI,
        )
    }
    fn hv_efi(&self) -> Option<PathBuf> {
        self.stage1_artifact(
            &self.hv_efi,
            self.uefi_release_dir().join("jos-hv.efi"),
            dom0::JOS_HV_EFI,
        )
    }
    fn firewall_image(&self) -> Option<PathBuf> {
        self.stage1_artifact(
            &self.firewall_image,
            self.firewall_image_path(),
            dom0::FIREWALL_IMAGE,
        )
    }
    fn chain_object(&self) -> Option<PathBuf> {
        self.stage1_artifact(
            &self.chain_object,
            self.chain_object_path(),
            dom0::VENTOY_CHAIN_OBJ,
        )
    }
    /// [`Self::chain_object`] if the kernel can load `geom_ventoy.ko` with
    /// it linked in (see [`ventoy::check_object`]): a module with an
    /// unresolved symbol would break Ventoy's normal boot as well.
    fn usable_chain_object(&self) -> Option<PathBuf> {
        let obj = self.chain_object()?;
        let checked = std::fs::read(&obj)
            .map_err(anyhow::Error::from)
            .and_then(|b| ventoy::check_object(&b));
        match checked {
            Ok(()) => Some(obj),
            Err(e) => {
                println!(
                    "   warning: {} not usable ({e:#}); geom_ventoy.ko is built without it",
                    obj.display()
                );
                None
            }
        }
    }
    pub fn rootfs(&self) -> PathBuf {
        self.work.join("rootfs")
    }
    pub fn tarball(&self) -> PathBuf {
        self.work.join(dom0::DIST_TARBALL)
    }
    pub fn manifest(&self) -> PathBuf {
        self.work.join(dom0::DIST_MANIFEST)
    }
    pub fn iso(&self) -> PathBuf {
        self.work.join(self.profile.iso_name())
    }
    /// Template images downloaded by earlier builds.
    pub fn images_cache(&self) -> PathBuf {
        self.work.join("images")
    }

    fn step(&self, msg: &str) {
        println!("==> {msg}");
    }

    fn s(p: &Path) -> String {
        unix(p)
    }

    /// Everything, in order.
    pub fn all(&self) -> anyhow::Result<()> {
        self.fetch()?;
        self.bins()?;
        self.rootfs_build()?;
        self.pack()?;
        self.iso_build()
    }

    // ------------------------------------------------------------------
    // fetch
    // ------------------------------------------------------------------

    /// Download the FreeBSD distribution sets and verify them against the
    /// release `MANIFEST`.
    pub fn fetch(&self) -> anyhow::Result<()> {
        let p = self.profile;
        let dir = self.dist_dir();
        self.step(&format!(
            "Fetching FreeBSD {} {} distribution sets into {}",
            p.freebsd_version,
            p.arch,
            dir.display()
        ));
        self.fs.mkdir_p(&dir)?;
        self.download(&p.dist_url("MANIFEST"), &dir.join("MANIFEST"))?;
        for file in &p.dists {
            let dst = dir.join(file);
            if dst.is_file() {
                println!("   {file}: already present");
            } else {
                self.download(&p.dist_url(file), &dst)?;
            }
        }
        if self.fs.dry_run && !dir.join("MANIFEST").is_file() {
            return Ok(());
        }
        let manifest = parse_freebsd_manifest(&std::fs::read_to_string(dir.join("MANIFEST"))?);
        for file in &p.dists {
            let entry = manifest
                .iter()
                .find(|e| &e.file == file)
                .ok_or_else(|| anyhow!("{file} not listed in FreeBSD MANIFEST"))?;
            DistManifest::verify_sha256(&dir.join(file), &entry.sha256)?;
            println!("   {file}: sha256 OK");
        }
        Ok(())
    }

    /// `fetch(1)` on FreeBSD, `curl` where it cannot be started (a shell
    /// reports that as status 127).
    fn download(&self, url: &str, dst: &Path) -> anyhow::Result<()> {
        let dst_s = Self::s(dst);
        match self.runner.run("fetch", &["-o", &dst_s, url]) {
            Ok(out) if out.success() => return Ok(()),
            Ok(out) if out.status != Some(127) => bail!("fetch {url}: {}", out.stderr.trim()),
            _ => {}
        }
        self.runner
            .run_checked("curl", &["-fL", "-o", &dst_s, url])
            .with_context(|| format!("downloading {url}"))?;
        Ok(())
    }

    // ------------------------------------------------------------------
    // bins
    // ------------------------------------------------------------------

    /// Build the Rust binaries that ship in the dom0: the host workspace,
    /// then the UEFI applications (best effort: a missing
    /// `x86_64-unknown-uefi` target only costs the graphical boot and the
    /// unikernel firewall image), then the firewall boot image.
    pub fn bins(&self) -> anyhow::Result<()> {
        self.step("Building release binaries");
        let manifest = self.repo.join("Cargo.toml");
        let home = cargo_home(std::env::var_os("CARGO_HOME"), std::env::var_os("HOME"));
        let rustflags = rustflags_config(&path_remaps(&self.repo, home.as_deref()));
        self.runner.run_checked(
            "cargo",
            &[
                "build",
                "--release",
                "--workspace",
                "--manifest-path",
                &Self::s(&manifest),
                "--config",
                &rustflags,
            ],
        )?;

        self.step("Building UEFI applications (jos-boot, jos-firewall, jos-hv)");
        let target_dir = Self::s(&self.repo.join("target/uefi"));
        for name in UEFI_CRATES {
            let manifest = self.repo.join("crates").join(name).join("Cargo.toml");
            let built = self.runner.run_checked(
                "cargo",
                &[
                    "build",
                    "--release",
                    "--manifest-path",
                    &Self::s(&manifest),
                    "--target",
                    UEFI_TARGET,
                    "--target-dir",
                    &target_dir,
                    "--config",
                    &rustflags,
                ],
            );
            if let Err(e) = built {
                not_built(name, &e, UEFI_TARGET);
            }
        }
        self.firewall_image_build()?;
        self.chain_object_build(&rustflags)
    }

    /// [`CHAIN_CRATE`] as the one object `geom_ventoy.ko` links in. Best
    /// effort like the UEFI applications: without it the module serves
    /// Ventoy's normal boot only. The object of an earlier build goes
    /// first, so a failed build never ships a stale one.
    fn chain_object_build(&self, rustflags: &str) -> anyhow::Result<()> {
        self.step(&format!("Building {CHAIN_CRATE} for geom_ventoy.ko"));
        let obj = self.chain_object_path();
        self.fs.remove_file(&obj)?;
        let manifest = Self::s(&self.repo.join("Cargo.toml"));
        let target_dir = Self::s(&self.repo.join(KERNEL_TARGET_DIR));
        let emit = format!("obj={}", Self::s(&obj));
        let mut args = vec![
            "rustc",
            "--release",
            "--manifest-path",
            &manifest,
            "--package",
            CHAIN_CRATE,
            "--target",
            KERNEL_TARGET,
            "--target-dir",
            &target_dir,
            "--config",
            rustflags,
            "--",
        ];
        args.extend(CHAIN_RUSTFLAGS);
        args.extend(["--emit", &emit]);
        if let Err(e) = self.runner.run_checked("cargo", &args) {
            not_built(CHAIN_CRATE, &e, KERNEL_TARGET);
        }
        Ok(())
    }

    /// Wrap `jos-firewall.efi` in the FAT image the bhyve UEFI bootrom
    /// boots (`EFI/BOOT/BOOTX64.EFI` on an unpartitioned volume, like the
    /// ISO's `efiboot.img`).
    pub fn firewall_image_build(&self) -> anyhow::Result<()> {
        let efi = self.uefi_release_dir().join("jos-firewall.efi");
        if !efi.is_file() && !self.fs.dry_run {
            println!("   no jos-firewall.efi; the unikernel image is not built");
            return Ok(());
        }
        let img = self.firewall_image_path();
        self.step(&format!("Building {}", img.display()));
        let dir = self.work.join("fwimg");
        self.fs.remove_tree(&dir)?;
        self.fs.copy(&efi, &dir.join(dom0::ESP_DEFAULT))?;
        self.runner.run_checked(
            "makefs",
            &[
                "-t",
                "msdos",
                "-o",
                "fat_type=12",
                "-o",
                "sectors_per_cluster=1",
                "-o",
                "volume_label=JOSFW",
                "-s",
                "2048k",
                &Self::s(&img),
                &Self::s(&dir),
            ],
        )?;
        Ok(())
    }

    // ------------------------------------------------------------------
    // rootfs
    // ------------------------------------------------------------------

    /// Extract FreeBSD, add packages, add JuanitOS.
    pub fn rootfs_build(&self) -> anyhow::Result<()> {
        let root = self.rootfs();
        let root_s = Self::s(&root);
        self.step(&format!("Building dom0 root at {root_s}"));
        self.fs.remove_tree(&root)?;
        self.fs.mkdir_p(&root)?;

        for file in &self.profile.dists {
            let src = self.dist_dir().join(file);
            self.runner
                .run_checked("tar", &["-xpf", &Self::s(&src), "-C", &root_s, "--unlink"])?;
        }

        self.install_packages()?;
        self.install_juanitos()?;
        Ok(())
    }

    /// pkg(8) repository configuration inside the root: the FreeBSD branch
    /// the profile asks for, and the local COSMIC repository when the
    /// profile points at one (copied into the root so it is usable both
    /// from the chroot now and from the installed system later).
    fn install_repositories(&self) -> anyhow::Result<()> {
        let root = self.rootfs();
        let branch = self.profile.package_branch()?;
        if branch != "quarterly" {
            self.fs.write(
                &root.join(dom0::FREEBSD_REPO_CONF.trim_start_matches('/')),
                &dom0::freebsd_repo_conf(branch),
            )?;
        }
        let Some(rel) = &self.profile.packages.local_repo else {
            return Ok(());
        };
        // The profile's directory, else the one this dom0 was installed
        // with: stage 2 has no build VM output but keeps its desktop.
        let has_catalogue =
            |d: &Path| d.join("packagesite.pkg").is_file() || d.join("packagesite.txz").is_file();
        let from_profile = self.repo.join(rel);
        let from_install = self
            .installed_root
            .join(dom0::COSMIC_REPO_DIR.trim_start_matches('/'));
        let Some(src) = [&from_profile, &from_install]
            .into_iter()
            .find(|d| has_catalogue(d))
        else {
            println!(
                "   warning: no package catalogue in {} (run tools/dev/cosmic-build.sh); \
                 COSMIC packages will not be installed",
                from_profile.display()
            );
            return Ok(());
        };
        let dst = root.join(dom0::COSMIC_REPO_DIR.trim_start_matches('/'));
        self.step(&format!(
            "Shipping the COSMIC package repository from {}",
            src.display()
        ));
        self.fs.copy_tree(src, &dst, &[])?;
        self.fs.write(
            &root.join(dom0::COSMIC_REPO_CONF.trim_start_matches('/')),
            &dom0::cosmic_repo_conf(),
        )?;
        Ok(())
    }

    fn install_packages(&self) -> anyhow::Result<()> {
        let root = self.rootfs();
        let root_s = Self::s(&root);
        let (required, optional) = self.profile.package_sets();
        self.step(&format!(
            "Installing packages ({} required, {} best-effort)",
            required.len(),
            optional.len()
        ));
        self.install_repositories()?;

        // pkg needs DNS and /dev inside the chroot (as release/tools/vmimage.subr).
        let resolv = self.installed_root.join("etc/resolv.conf");
        if resolv.is_file() {
            self.fs.copy(&resolv, &root.join("etc/resolv.conf"))?;
        }
        let devfs = format!("{root_s}/dev");
        self.runner
            .run_checked("mount", &["-t", "devfs", "devfs", &devfs])?;

        let result = (|| {
            // Every pkg call runs with the chroot's own database and
            // catalogue; `ASSUME_ALWAYS_YES` also answers the bootstrap
            // prompt. A fresh root has no catalogue, so `update` must come
            // before the first `install` (as release/tools/vmimage.subr).
            let pkg = |args: &[&str]| -> Vec<String> {
                let mut v = vec![
                    "ASSUME_ALWAYS_YES=yes".to_string(),
                    "pkg".to_string(),
                    "-c".to_string(),
                    root_s.clone(),
                ];
                v.extend(args.iter().map(|s| s.to_string()));
                v
            };
            let run_pkg = |args: &[&str]| {
                let argv = pkg(args);
                let argv: Vec<&str> = argv.iter().map(String::as_str).collect();
                self.runner.run_checked("env", &argv)
            };
            run_pkg(&["bootstrap", "-y"])?;
            run_pkg(&["update", "-f"])?;
            let mut args = vec!["install", "-y"];
            args.extend(required.iter().copied());
            run_pkg(&args)?;
            for name in &optional {
                if run_pkg(&["install", "-y", name]).is_err() {
                    println!("   warning: optional package {name} not installed");
                }
            }
            run_pkg(&["clean", "-ay"])?;
            Ok::<(), anyhow::Error>(())
        })();

        let _ = self.runner.run("umount", &[&devfs]);
        result
    }

    fn install_juanitos(&self) -> anyhow::Result<()> {
        let root = self.rootfs();
        self.step("Installing JuanitOS into the root");

        for bin in dom0::BINARIES {
            let src = self.bins.join(bin);
            if !src.is_file() && !self.fs.dry_run {
                bail!(
                    "{} not found; run `jos-release bins` or pass --bins",
                    src.display()
                );
            }
            let dst = root.join("usr/local/bin").join(bin);
            self.fs
                .copy(&src, &dst)
                .and_then(|()| self.fs.chmod(&dst, 0o755))?;
        }

        for (path, content, exec) in dom0::static_files() {
            let dst = root.join(path.trim_start_matches('/'));
            if exec {
                self.fs.write_executable(&dst, &content)?;
            } else {
                self.fs.write(&dst, &content)?;
            }
        }

        match self.firewall_image() {
            Some(img) => self.fs.copy(
                &img,
                &root.join(dom0::FIREWALL_IMAGE.trim_start_matches('/')),
            )?,
            None => println!("   no unikernel firewall image: sys-firewall will need --os freebsd"),
        }
        match self.boot_efi() {
            Some(efi) => self
                .fs
                .copy(&efi, &root.join(dom0::JOS_BOOT_EFI.trim_start_matches('/')))?,
            None => {
                println!("   no jos-boot.efi: the ESP will boot loader.efi directly (text boot)")
            }
        }
        match self.hv_efi() {
            Some(efi) => self
                .fs
                .copy(&efi, &root.join(dom0::JOS_HV_EFI.trim_start_matches('/')))?,
            None => {
                println!("   no jos-hv.efi: the boot menu's hypervisor entry has nothing to load")
            }
        }
        if let Some(obj) = self.chain_object() {
            self.fs.copy(
                &obj,
                &root.join(dom0::VENTOY_CHAIN_OBJ.trim_start_matches('/')),
            )?;
        }
        self.install_splash()?;
        mac::install(
            &self.fs,
            &root,
            false,
            &self.profile.version,
            &self.profile.freebsd_version,
        )?;
        if let Err(e) = self.bootwatch_module() {
            println!(
                "   warning: jos_bootwatch.ko not built ({e:#}); a quiet boot that \
                 cannot mount its root stays on the splash"
            );
        }
        for (name, without) in [
            (
                dom0::VMSVGA_MODULE,
                "no desktop on VirtualBox's VMSVGA or QEMU's vmware display",
            ),
            (
                dom0::EFIFB_MODULE,
                "no desktop on a GPU that drm-kmod does not drive",
            ),
        ] {
            if let Err(e) = self.drm_module(name) {
                println!("   warning: {name}.ko not built ({e:#}); {without}");
            }
        }

        // Base has no /etc/fstab; the installer and the ISO step write
        // their own, but an empty one keeps rc quiet in between.
        self.fs.write(&root.join("etc/fstab"), "")?;
        self.fs
            .write(&root.join("etc/motd.template"), &motd(self.profile))?;
        self.fs
            .mkdir_p(&root.join("usr/local/etc/juanitos/qubes"))?;

        if self.profile.source.include {
            self.install_source()?;
        }

        let path = root.join(dom0::RELEASE_INFO_PATH.trim_start_matches('/'));
        self.release_info()
            .to_toml()
            .and_then(|text| self.fs.write(&path, &text))?;
        Ok(())
    }

    /// The kernel splashes: the boot card with the first two stages lit,
    /// which is exactly what `jos-boot` left on the screen, and the same
    /// card on its way down for the end of the shutdown. The pictures
    /// never change, so they are rendered once per process.
    fn install_splash(&self) -> anyhow::Result<()> {
        static PNGS: std::sync::OnceLock<Result<Vec<Vec<u8>>, jos_gfx::png::PngError>> =
            std::sync::OnceLock::new();
        let root = self.rootfs();
        PNGS.get_or_init(|| {
            [kernel_splash_card(), kernel_shutdown_card()]
                .iter()
                .map(jos_gfx::png::encode)
                .collect()
        })
        .as_ref()
        .map_err(ToString::to_string)
        .map_err(anyhow::Error::msg)
        .and_then(|pngs| {
            [dom0::BOOT_SPLASH_PNG, dom0::SHUTDOWN_SPLASH_PNG]
                .iter()
                .zip(pngs)
                .try_for_each(|(path, png)| {
                    self.fs
                        .write_bytes(&root.join(path.trim_start_matches('/')), png)
                })
                .map_err(Into::into)
        })
    }

    /// Copy this repository into the root (for stage 2: building JuanitOS
    /// on JuanitOS) and vendor the crates so that works offline.
    fn install_source(&self) -> anyhow::Result<()> {
        let dst = self.rootfs().join(INSTALLED_SOURCE.trim_start_matches('/'));
        self.step(&format!("Copying source tree to {}", dst.display()));
        self.fs.remove_tree(&dst)?;
        let excludes = source_excludes(self.profile.source.vendor);
        let excludes: Vec<&str> = excludes.iter().map(String::as_str).collect();
        self.fs.copy_tree(&self.repo, &dst, &excludes)?;
        if self.profile.source.vendor {
            let manifest = dst.join("Cargo.toml");
            let vendor = dst.join("vendor");
            self.runner.run_checked(
                "cargo",
                // Versioned like the registry's own directories, so the
                // two remap to the same paths (see `path_remaps`).
                &[
                    "vendor",
                    "--versioned-dirs",
                    "--manifest-path",
                    &Self::s(&manifest),
                    &Self::s(&vendor),
                ],
            )?;
            // Keep the repository's own config (the `cargo xtask` alias)
            // and add the vendored source on top.
            let repo_config =
                std::fs::read_to_string(self.repo.join(".cargo/config.toml")).unwrap_or_default();
            self.fs.write(
                &dst.join(".cargo/config.toml"),
                &vendored_cargo_config(&repo_config),
            )?;
        }
        Ok(())
    }

    /// Stamp: what was built, where, and which bootstrap stage this is.
    pub fn release_info(&self) -> ReleaseInfo {
        let p = self.profile;
        let previous = self
            .installed_root
            .join(dom0::RELEASE_INFO_PATH.trim_start_matches('/'));
        let (built_on, stage) = match std::fs::read_to_string(previous)
            .ok()
            .and_then(|t| ReleaseInfo::from_toml(&t).ok())
        {
            Some(prev) => ("juanitos".to_string(), prev.stage + 1),
            None => ("freebsd".to_string(), 1),
        };
        let git_rev = self
            .runner
            .run(
                "git",
                &["-C", &Self::s(&self.repo), "rev-parse", "--short", "HEAD"],
            )
            .ok()
            .filter(|o| o.success())
            .map(|o| o.stdout.trim().to_string())
            .filter(|s| !s.is_empty());
        let rustc = self
            .runner
            .run("rustc", &["-V"])
            .ok()
            .filter(|o| o.success())
            .map(|o| o.stdout.trim().to_string())
            .filter(|s| !s.is_empty());
        let (required, optional) = p.package_sets();
        ReleaseInfo {
            version: p.version.clone(),
            freebsd_version: p.freebsd_version.clone(),
            arch: p.arch.clone(),
            built_at: build_time(std::env::var("SOURCE_DATE_EPOCH").ok().as_deref()),
            built_on,
            stage,
            packages: required
                .iter()
                .chain(optional.iter())
                .map(|s| s.to_string())
                .collect(),
            git_rev,
            rustc,
        }
    }

    // ------------------------------------------------------------------
    // pack
    // ------------------------------------------------------------------

    /// Tar the root into `juanitos-dom0.txz` and write its MANIFEST. This
    /// single artifact is what both the live medium and the installer use.
    pub fn pack(&self) -> anyhow::Result<()> {
        let tarball = self.tarball();
        self.step(&format!("Packing {}", tarball.display()));
        // bsdtar: multi-threaded xz (a single thread takes half an hour
        // for a 2 GB root in a VM).
        self.runner.run_checked(
            "tar",
            &[
                "-C",
                &Self::s(&self.rootfs()),
                "-cJf",
                &Self::s(&tarball),
                "--options",
                "xz:threads=0",
                "--numeric-owner",
                ".",
            ],
        )?;
        if self.fs.dry_run && !tarball.is_file() {
            return self.fs.write(&self.manifest(), "").map_err(Into::into);
        }
        let len = std::fs::metadata(&tarball)?.len();
        let mut m = DistManifest::default();
        m.add(sha256_file(&tarball)?, len, dom0::DIST_TARBALL.to_string());
        self.fs.write(&self.manifest(), &m.render())?;
        println!("   {}", m.render().trim_end());
        Ok(())
    }

    // ------------------------------------------------------------------
    // iso
    // ------------------------------------------------------------------

    /// Turn the root into a live/install ISO (mirrors FreeBSD's
    /// `release/amd64/mkisoimages.sh`).
    pub fn iso_build(&self) -> anyhow::Result<()> {
        let p = self.profile;
        let root = self.rootfs();
        let iso = self.iso();
        self.step(&format!("Building {}", iso.display()));

        // Live overlay.
        let opts = Dom0Options {
            hostname: "juanitos-live".into(),
            gui: p.packages.gui,
            serial_console: true,
            // The live medium runs the installer on the text console; the
            // KMS driver is chosen for the installed system.
            gpu_module: None,
            // Nothing is reserved on the live medium: the installer must
            // see every device.
            pptdevs: Vec::new(),
            // The installer's Keyboard page loads keymaps as they are tried.
            keymap: None,
            // The live medium has no pool of its own to unlock.
            encrypted: false,
        };
        self.fs
            .write(&root.join("etc/fstab"), &dom0::live_fstab(&p.label))?;
        self.fs.write(
            &root.join("etc/rc.conf"),
            &dom0::rc_conf(Flavor::Live, &opts),
        )?;
        let mut loader_conf = dom0::loader_conf(Flavor::Live, &opts);
        let chain = match self.ventoy_module() {
            Ok(Some(chain)) => {
                loader_conf.push_str(&ventoy::loader_conf_lines());
                chain
            }
            Ok(None) => false,
            Err(e) => {
                println!(
                    "   warning: geom_ventoy.ko not built ({e:#}); \
                     the ISO needs Ventoy >= 1.1.08 or a dd-written stick"
                );
                false
            }
        };
        self.fs
            .write(&root.join("boot/loader.conf"), &loader_conf)?;
        let grub = self.grub_module().unwrap_or_else(|e| {
            println!("   warning: {}.mod not built ({e:#})", dom0::GRUB_MODULE);
            false
        });
        self.direct_boot(grub && chain)?;
        self.fs
            .write_executable(&root.join("etc/rc.local"), &dom0::live_rc_local())?;

        // The dom0 tarball the installer extracts.
        let dist = root.join(dom0::DIST_DIR.trim_start_matches('/'));
        self.fs
            .copy(&self.tarball(), &dist.join(dom0::DIST_TARBALL))?;
        self.fs
            .copy(&self.manifest(), &dist.join(dom0::DIST_MANIFEST))?;
        self.ship_template_images(&dist.join(dom0::DIST_IMAGES));

        // EFI system partition image: jos-boot.efi as the default boot
        // file when shipped, FreeBSD's loader next to it.
        let esp_dir = self.work.join("efiboot");
        let esp_img = self.work.join("efiboot.img");
        self.fs.remove_tree(&esp_dir)?;
        let has_jos_boot = self.boot_efi().is_some()
            || root
                .join(dom0::JOS_BOOT_EFI.trim_start_matches('/'))
                .is_file();
        let has_ia32 = root
            .join(dom0::LOADER_IA32_EFI.trim_start_matches('/'))
            .is_file();
        let has_hv = self.hv_efi().is_some()
            || root
                .join(dom0::JOS_HV_EFI.trim_start_matches('/'))
                .is_file();
        let has_mac = dom0::MAC_FILES
            .iter()
            .all(|(src, _)| root.join(src.trim_start_matches('/')).is_file());
        for (src, dst) in dom0::esp_files(has_jos_boot, has_ia32, has_hv, has_mac) {
            self.fs
                .copy(&root.join(src.trim_start_matches('/')), &esp_dir.join(dst))?;
        }
        self.runner.run_checked(
            "makefs",
            &[
                "-t",
                "msdos",
                "-o",
                "fat_type=16",
                "-o",
                "sectors_per_cluster=1",
                "-o",
                "volume_label=EFISYS",
                "-s",
                "8192k",
                &Self::s(&esp_img),
                &Self::s(&esp_dir),
            ],
        )?;

        // The same files as ordinary ISO 9660 entries. Firmware that reads
        // the disc's file system finds them there (Ventoy looks for
        // EFI/BOOT/BOOTX64.EFI, as Debian and Ubuntu media provide), and
        // jos-boot loads the loader from its own volume, so the loader must
        // be visible there too. The Mac Startup Manager's files stay on
        // the ESP: the live root has no use for them.
        self.fs.copy_tree(&esp_dir, &root, &MAC_ONLY)?;

        let bios = p.bios && root.join("boot/cdboot").is_file();
        let args = iso_args(p, &root, &esp_img, &iso, bios);
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        self.runner.run_checked("makefs", &args)?;
        self.make_hybrid(&root, &iso, bios)?;

        if !self.fs.dry_run {
            let sha = sha256_file(&iso)?;
            self.fs.write(
                &iso.with_extension("iso.sha256"),
                &format!("{sha}  {}\n", p.iso_name()),
            )?;
            println!("   sha256 {sha}");
        }
        println!("\nDone: {}", iso.display());
        Ok(())
    }
}

impl Builder<'_> {
    /// [`SHIPPED_TEMPLATES`]' images and checksum lists into `dst`, which
    /// the installer copies into the new dom0's image cache. Best effort:
    /// without them, `jos setup` needs the image from a USB stick.
    fn ship_template_images(&self, dst: &Path) {
        self.step("Shipping the template images");
        let recipes = template::RECIPES
            .iter()
            .filter(|r| SHIPPED_TEMPLATES.contains(&r.name));
        for r in recipes {
            if let Err(e) = self.ship_template_image(r, dst) {
                println!(
                    "   warning: no {} image on the medium ({e:#}); `jos setup` will need \
                     --image and --checksums",
                    r.name
                );
            }
        }
    }

    /// One recipe's image and checksum list, verified: from the build's
    /// cache, else the running dom0's (stage 2), else downloaded.
    fn ship_template_image(&self, r: &Recipe, dst: &Path) -> anyhow::Result<()> {
        let cache = self.images_cache();
        let cfg = GlobalConfig {
            cache_dir: Self::s(&self.work),
            ..GlobalConfig::default()
        };
        let installed = self
            .installed_root
            .join(GlobalConfig::default().cache_dir.trim_start_matches('/'))
            .join("images");
        let sums = format!("{}.checksums", r.name);
        for name in [sums.as_str(), r.image_file()] {
            let (from, to) = (installed.join(name), cache.join(name));
            if from.is_file() && !to.is_file() {
                self.fs.copy(&from, &to)?;
            }
        }
        let store = QubeStore::new(self.work.join("qubes"));
        let image = TemplateInstaller {
            runner: self.runner,
            cfg: &cfg,
            store: &store,
            dry_run: self.fs.dry_run,
        }
        .fetch(r, None)?;
        self.fs.copy(&cache.join(&sums), &dst.join(&sums))?;
        // The recipes share the image: it is copied once.
        let shipped = dst.join(r.image_file());
        if !shipped.is_file() {
            self.fs.copy(&image, &shipped)?;
        }
        Ok(())
    }

    /// FreeBSD kernel sources for building modules: the running system's
    /// `/usr/src/sys` when it matches, else `src.txz` of the profile's
    /// release (verified against its MANIFEST), extracted under the work
    /// directory.
    fn kernel_sources(&self) -> anyhow::Result<PathBuf> {
        let installed = self.installed_root.join("usr/src/sys");
        if installed.join("conf/kmod.mk").is_file() {
            return Ok(installed);
        }
        let dir = self.dist_dir();
        let src = dir.join(SRC_SET);
        if !src.is_file() {
            self.fs.mkdir_p(&dir)?;
            if !dir.join("MANIFEST").is_file() {
                self.download(&self.profile.dist_url("MANIFEST"), &dir.join("MANIFEST"))?;
            }
            self.download(&self.profile.dist_url(SRC_SET), &src)?;
        }
        if !self.fs.dry_run {
            let manifest = parse_freebsd_manifest(&std::fs::read_to_string(dir.join("MANIFEST"))?);
            let entry = manifest
                .iter()
                .find(|e| e.file == SRC_SET)
                .ok_or_else(|| anyhow!("{SRC_SET} not listed in FreeBSD MANIFEST"))?;
            DistManifest::verify_sha256(&src, &entry.sha256)?;
        }
        let out = self.work.join("src");
        let sys = out.join("usr/src/sys");
        if !sys.join("conf/kmod.mk").is_file() {
            self.fs.mkdir_p(&out)?;
            self.runner.run_checked(
                "tar",
                &["-xf", &Self::s(&src), "-C", &Self::s(&out), "usr/src/sys"],
            )?;
        }
        Ok(sys)
    }

    /// `members` of the source tarball `t` of `project`, fetched into the
    /// dist directory and sha256-checked, extracted under the work
    /// directory unless `probe` (one of the extracted files) is there.
    fn tarball_sources(
        &self,
        t: &Tarball,
        project: &str,
        members: &[&str],
        probe: &str,
    ) -> anyhow::Result<PathBuf> {
        let dir = self.dist_dir();
        let tarball = dir.join(t.tarball());
        if !tarball.is_file() {
            self.fs.mkdir_p(&dir)?;
            self.download(&t.url, &tarball)?;
        }
        if !self.fs.dry_run {
            DistManifest::verify_sha256(&tarball, &t.sha256)?;
        }
        let name = t.source_dir(project);
        let src = self.work.join(&name);
        if !src.join(probe).is_file() {
            let mut args = vec![
                "-xf".to_string(),
                Self::s(&tarball),
                "-C".to_string(),
                Self::s(&self.work),
            ];
            args.extend(members.iter().map(|m| format!("{name}/{m}")));
            let args: Vec<&str> = args.iter().map(String::as_str).collect();
            self.runner.run_checked("tar", &args)?;
        }
        Ok(src)
    }

    /// GRUB's headers for building its module (`[grub]` in the profile).
    fn grub_sources(&self) -> anyhow::Result<PathBuf> {
        self.tarball_sources(
            &self.profile.grub,
            "grub",
            &["include"],
            "include/grub/dl.h",
        )
    }

    /// drm-kmod's LinuxKPI and DRM headers and the make fragments
    /// `freebsd/jos_kmsfb/kmsfb.mk` includes (`[drm_kmod]` in the profile).
    fn drm_kmod_sources(&self) -> anyhow::Result<PathBuf> {
        self.tarball_sources(
            &self.profile.drm_kmod,
            "drm-kmod",
            DRM_KMOD_MEMBERS,
            "compiler_flags.mk",
        )
    }

    /// The source directory `freebsd/<name>` when it is in the tree (a
    /// release tarball may leave it out).
    fn vendored(&self, name: &str) -> Option<PathBuf> {
        let dir = self.repo.join("freebsd").join(name);
        dir.join("Makefile").is_file().then_some(dir)
    }

    /// `make -C <work>/<name> <vars>` in a fresh copy of `src`, returning
    /// the bytes of `<output>` it built (empty with `--dry-run`).
    fn make_copy(
        &self,
        src: &Path,
        name: &str,
        vars: &[&str],
        output: &str,
    ) -> anyhow::Result<Vec<u8>> {
        let build = self.work.join(name);
        self.fs.remove_tree(&build)?;
        self.fs.copy_tree(src, &build, &[])?;
        let build_s = Self::s(&build);
        let mut args = vec!["-C", build_s.as_str()];
        args.extend(vars);
        self.runner.run_checked("make", &args)?;
        if self.fs.dry_run {
            return Ok(Vec::new());
        }
        Ok(std::fs::read(build.join(output))?)
    }

    /// Build the kernel module `freebsd/<name>` (a `bsd.kmod.mk` Makefile)
    /// against the release's kernel sources, with the `make` variables
    /// `vars` on top. `None` when the source is not in the tree; the
    /// module's bytes otherwise.
    fn build_kmod(&self, name: &str, vars: &[&str]) -> anyhow::Result<Option<Vec<u8>>> {
        let Some(src) = self.vendored(name) else {
            return Ok(None);
        };
        self.make_kmod(&src, name, vars).map(Some)
    }

    /// [`Self::build_kmod`] of the source directory `src`.
    fn make_kmod(&self, src: &Path, name: &str, vars: &[&str]) -> anyhow::Result<Vec<u8>> {
        self.step(&format!("Building {name}.ko"));
        let sys = format!("SYSDIR={}", Self::s(&self.kernel_sources()?));
        let mut all = vec![sys.as_str()];
        all.extend(vars);
        self.make_copy(src, name, &all, &format!("{name}.ko"))
    }

    /// Install a module into the root's `dir` and refresh its
    /// `linker.hints` (best effort: the loader also finds a module by
    /// file name).
    fn install_kmod(&self, dir: &str, name: &str, bytes: &[u8]) -> anyhow::Result<()> {
        let dir = self.rootfs().join(dir);
        self.fs
            .write_bytes(&dir.join(format!("{name}.ko")), bytes)?;
        let _ = self.runner.run("kldxref", &[&Self::s(&dir)]);
        Ok(())
    }

    /// `geom_ventoy.ko` in the live root (see [`ventoy`]), with the chain
    /// blob reader when there is one: `Some(true)` when it has it, `None`
    /// when there is nothing to build (no vendored source).
    fn ventoy_module(&self) -> anyhow::Result<Option<bool>> {
        let chain = self
            .usable_chain_object()
            .map(|obj| format!("CHAIN_OBJ={}", Self::s(&obj)));
        let Some(mut bytes) = self.build_kmod(VENTOY_MODULE, chain.as_deref().as_slice())? else {
            return Ok(None);
        };
        if !self.fs.dry_run {
            let at = ventoy::patch_module(&mut bytes)?;
            println!("   Ventoy disk map at file offset {at:#x}");
        }
        self.install_kmod("boot/kernel", VENTOY_MODULE, &bytes)?;
        Ok(Some(chain.is_some()))
    }

    /// Ventoy's direct kernel boot (64-bit UEFI), when the ISO has what it
    /// needs (`jos_efi.mod`, and a `geom_ventoy.ko` reading the chain
    /// blob): its GRUB script in the root and the `.vcfg` that offers it
    /// next to the ISO. Otherwise neither, nor one from an earlier build.
    fn direct_boot(&self, possible: bool) -> anyhow::Result<()> {
        let cfg = self
            .rootfs()
            .join(ventoy::DIRECT_CFG.trim_start_matches('/'));
        let vcfg = self.iso().with_extension("iso.vcfg");
        if !possible {
            println!("   Ventoy's direct kernel boot (64-bit UEFI) is unavailable");
            self.fs.remove_file(&cfg)?;
            self.fs.remove_file(&vcfg)?;
            return Ok(());
        }
        let bootwatch = self
            .rootfs()
            .join(format!("boot/modules/{}.ko", dom0::BOOTWATCH_MODULE))
            .is_file();
        self.fs
            .write(&cfg, &ventoy::direct_cfg(&self.profile.label, bootwatch))?;
        self.fs.write(&vcfg, &ventoy::vcfg())?;
        Ok(())
    }

    /// `jos_efi.mod` on the live ISO (see `freebsd/grub`): built with
    /// GRUB's headers, installed where Ventoy's GRUB loads it from.
    /// `Ok(false)` when there is nothing to build.
    fn grub_module(&self) -> anyhow::Result<bool> {
        let Some(src) = self.vendored(GRUB_DIR) else {
            return Ok(false);
        };
        self.step(&format!("Building {}.mod", dom0::GRUB_MODULE));
        let grub = self.grub_sources()?;
        let var = format!("GRUB={}", Self::s(&grub));
        let output = format!("{}.mod", dom0::GRUB_MODULE);
        let bytes = self.make_copy(&src, GRUB_DIR, &[&var], &output)?;
        let dst = self
            .rootfs()
            .join(dom0::GRUB_MODULE_PATH.trim_start_matches('/'));
        self.fs.write_bytes(&dst, &bytes)?;
        Ok(true)
    }

    /// `jos_bootwatch.ko` (see `freebsd/jos_bootwatch`): a muted boot that
    /// cannot mount its root shows the kernel messages instead of an
    /// endless splash. Shipped in the dom0 (live and installed) with its
    /// own `loader.conf.d` file, so the loader never names a module that
    /// was not built.
    fn bootwatch_module(&self) -> anyhow::Result<()> {
        let Some(bytes) = self.build_kmod(dom0::BOOTWATCH_MODULE, &[])? else {
            return Ok(());
        };
        self.install_kmod("boot/modules", dom0::BOOTWATCH_MODULE, &bytes)?;
        let (path, content) = dom0::bootwatch_loader_conf();
        self.fs
            .write(&self.rootfs().join(path.trim_start_matches('/')), &content)?;
        Ok(())
    }

    /// The DRM driver `freebsd/<name>` (built on [`KMSFB_DIR`] against
    /// drm-kmod) in the dom0's `/boot/modules`: `jos_vmsvga.ko`, the KMS
    /// driver of the VMware SVGA II device VirtualBox and QEMU emulate,
    /// which the installer names in `jos_kms_module` when it finds the
    /// device, as it names `amdgpu` or `i915kms`; `jos_efifb.ko`, the
    /// UEFI frame buffer fallback of `jos_kms_fallback`.
    fn drm_module(&self, name: &str) -> anyhow::Result<()> {
        let Some(src) = self.vendored(name) else {
            return Ok(());
        };
        let drm = format!("DRMKMOD={}", Self::s(&self.drm_kmod_sources()?));
        let kmsfb = format!(
            "KMSFB={}",
            Self::s(&self.repo.join("freebsd").join(KMSFB_DIR))
        );
        let bytes = self.make_kmod(&src, name, &[&drm, &kmsfb])?;
        self.install_kmod("boot/modules", name, &bytes)
    }

    /// Make the ISO bootable when written to a USB stick, as FreeBSD's
    /// `mkisoimages.sh` does: a protective MBR plus a GPT in the ISO's
    /// system area, with `isoboot` for BIOS and a partition pointing at
    /// the El Torito EFI image for UEFI firmware (which only honours El
    /// Torito on optical media).
    ///
    /// Unlike `mkisoimages.sh`, the GPT is whole: the ISO grows by
    /// [`GPT_TAIL`] bytes for the backup header and table, which the GPT's
    /// primary header points at. Without them the GPT is damaged, and
    /// firmware built on Intel's partition driver (EDK II, and the EFI 1.1
    /// code Apple's descends from) "repairs" it by writing a backup over
    /// the end of the ISO 9660 data. Only a protective MBR, no hybrid MBR:
    /// an MBR with real partitions makes a Mac offer the stick as a BIOS
    /// ("Windows") boot instead of an EFI one. See `docs/mac.md`.
    fn make_hybrid(&self, root: &Path, iso: &Path, bios: bool) -> anyhow::Result<()> {
        let pmbr = root.join(dom0::PMBR.trim_start_matches('/'));
        if !pmbr.is_file() && !self.fs.dry_run {
            println!("   no boot/pmbr: the ISO boots from optical media only");
            return Ok(());
        }
        let iso_s = Self::s(iso);
        let out = self
            .runner
            .run_checked("etdump", &["--format", "shell", &iso_s])?;
        let (esp, size) = if self.fs.dry_run {
            (etdump_efi_entry(&out.stdout).unwrap_or((0, 0)), 0)
        } else {
            let esp = etdump_efi_entry(&out.stdout)
                .ok_or_else(|| anyhow::anyhow!("{iso_s}: no EFI El Torito entry"))?;
            (esp, std::fs::metadata(iso)?.len())
        };
        let capacity = size + GPT_TAIL;
        self.runner
            .run_checked("truncate", &["-s", &capacity.to_string(), &iso_s])?;
        let img = self.work.join("hybrid.img");
        let isoboot = root.join("boot/isoboot");
        let args = hybrid_args(
            &pmbr,
            (bios && isoboot.is_file()).then_some(isoboot.as_path()),
            esp,
            capacity,
            &img,
        );
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        self.runner.run_checked("mkimg", &args)?;
        self.runner.run_checked(
            "dd",
            &[
                &format!("if={}", Self::s(&img)),
                &format!("of={iso_s}"),
                "bs=32k",
                "count=1",
                "conv=notrunc",
            ],
        )?;
        let tail = (capacity / 512).saturating_sub(GPT_TAIL / 512).to_string();
        self.runner.run_checked(
            "dd",
            &[
                &format!("if={}", Self::s(&img)),
                &format!("of={iso_s}"),
                "bs=512",
                &format!("skip={tail}"),
                &format!("seek={tail}"),
                &format!("count={}", GPT_TAIL / 512),
                "conv=notrunc",
            ],
        )?;
        self.fs.remove_file(&img)?;
        Ok(())
    }
}

/// The top of the ESP entries [`dom0::MAC_FILES`] and
/// [`dom0::ESP_MAC_BOOT`] add, which the ISO 9660 root leaves out.
const MAC_ONLY: [&str; 2] = ["System", ".VolumeIcon.icns"];

/// What the hybrid ISO grows by for the backup GPT (a header and a
/// 128-entry table: 33 sectors), past the ISO 9660 volume.
const GPT_TAIL: u64 = 32 * 1024;

/// Cargo's target directory for [`KERNEL_TARGET`], in the repository.
const KERNEL_TARGET_DIR: &str = "target/kernel";

/// Where `bins` leaves [`CHAIN_CRATE`]'s object in `repo`: inside the
/// target directory cargo creates, so nothing else has to.
pub fn chain_object_in(repo: &Path) -> PathBuf {
    repo.join(KERNEL_TARGET_DIR)
        .join(KERNEL_TARGET)
        .join("release/jos_ventoy_chain.o")
}

/// A best-effort build that failed: what it was and how to enable it.
fn not_built(name: &str, e: &dyn std::fmt::Display, target: &str) {
    let e = e.to_string();
    let last = e.lines().last().unwrap_or("").trim();
    println!("   warning: {name} not built ({last}); `rustup target add {target}` enables it");
}

/// `(lba, sectors)` of the EFI boot image from `etdump --format shell`:
/// one `et_platform=efi;et_system=i386;et_lba=20;et_sectors=4096` line
/// per El Torito entry (LBA in 2048-byte blocks, sectors in 512 bytes).
pub fn etdump_efi_entry(text: &str) -> Option<(u64, u64)> {
    text.lines().find_map(|line| {
        let field = |name: &str| {
            line.split(';')
                .find_map(|kv| kv.trim().strip_prefix(name)?.strip_prefix('='))
        };
        if field("et_platform")? != "efi" {
            return None;
        }
        Some((
            field("et_lba")?.parse().ok()?,
            field("et_sectors")?.parse().ok()?,
        ))
    })
}

/// `mkimg` arguments for the hybrid boot area (see `make_hybrid`).
pub fn hybrid_args(
    pmbr: &Path,
    isoboot: Option<&Path>,
    (lba, sectors): (u64, u64),
    capacity: u64,
    out: &Path,
) -> Vec<String> {
    let mut a: Vec<String> = vec![
        "-s".into(),
        "gpt".into(),
        "--capacity".into(),
        capacity.to_string(),
        "-b".into(),
        unix(pmbr),
    ];
    if let Some(isoboot) = isoboot {
        a.push("-p".into());
        a.push(format!("freebsd-boot:={}", unix(isoboot)));
    }
    a.push("-p".into());
    a.push(format!("efi::{}:{}", sectors * 512, lba * 2048));
    a.push("-o".into());
    a.push(unix(out));
    a
}

/// What `install_source` leaves out of the copied repository: VCS data and
/// everything `.gitignore` marks as build output or scratch, including the
/// UEFI crates' own `target/` (they are separate workspaces). `vendor/` is
/// skipped too when `cargo vendor` is about to regenerate it: a dom0
/// rebuilding itself would otherwise copy its existing one first, and a
/// symbolic link there would be followed by `cargo vendor` and shipped as
/// a link.
pub fn source_excludes(vendor: bool) -> Vec<String> {
    let mut v: Vec<String> = [".git", "target", "release/out", "work"]
        .iter()
        .map(|s| s.to_string())
        .collect();
    v.extend(UEFI_CRATES.iter().map(|c| format!("crates/{c}/target")));
    if vendor {
        v.push("vendor".into());
    }
    v
}

/// `.cargo/config.toml` of the installed source tree: the repository's
/// own settings (the `cargo xtask` alias) plus the vendored crates as
/// the source for crates.io, so stage 2 builds offline.
pub fn vendored_cargo_config(repo_config: &str) -> String {
    let mut out = repo_config.trim_end().to_string();
    if out.contains("[source.vendored-sources]") {
        // Already a vendored copy (stage 2 building stage 3): adding the
        // tables again would make cargo reject the file as a duplicate.
        out.push('\n');
        return out;
    }
    if !out.is_empty() {
        out.push_str("\n\n");
    }
    out.push_str(
        "[source.crates-io]\nreplace-with = \"vendored-sources\"\n\n\
         [source.vendored-sources]\ndirectory = \"vendor\"\n",
    );
    out
}

/// The picture `vt(4)` centres on the screen while the kernel boots muted.
pub fn kernel_splash_card() -> jos_gfx::Image {
    let mut scene = jos_gfx::Scene::new();
    scene.reach(jos_gfx::Stage::Kernel);
    scene.render_card()
}

/// The kernel's shutdown splash: what the daemon's last frame leaves
/// once storage is gone too, boot and kernel lit and the status line
/// saying "SHUTTING DOWN" (the boot picture at that point would say
/// "STARTING STORAGE").
pub fn kernel_shutdown_card() -> jos_gfx::Image {
    let mut scene = jos_gfx::Scene::new();
    scene.reach(jos_gfx::Stage::Kernel);
    scene.shutting_down = true;
    scene.render_card()
}

/// Render a path with forward slashes: these are FreeBSD paths even when
/// a dry run happens on Windows.
pub fn unix(p: &Path) -> String {
    p.to_string_lossy().replace('\\', "/")
}

/// `makefs -t cd9660 ...` arguments, as in `mkisoimages.sh`.
pub fn iso_args(p: &Profile, root: &Path, esp_img: &Path, iso: &Path, bios: bool) -> Vec<String> {
    let mut a: Vec<String> = vec!["-t".into(), "cd9660".into()];
    if bios && p.bios {
        a.push("-o".into());
        a.push(format!(
            "bootimage=i386;{}",
            unix(&root.join("boot/cdboot"))
        ));
        a.push("-o".into());
        a.push("no-emul-boot".into());
    }
    a.push("-o".into());
    a.push(format!("bootimage=i386;{}", unix(esp_img)));
    a.push("-o".into());
    a.push("no-emul-boot".into());
    a.push("-o".into());
    a.push("platformid=efi".into());
    a.push("-o".into());
    a.push("rockridge".into());
    a.push("-o".into());
    a.push(format!("label={}", p.label));
    a.push("-o".into());
    a.push("publisher=JuanitOS".into());
    a.push(unix(iso));
    a.push(unix(root));
    a
}

fn motd(p: &Profile) -> String {
    format!(
        "JuanitOS {} (FreeBSD {} {})\n\
         FreeBSD + bhyve, QubesOS style. `jos doctor`, `jos ls`, `jos-install`.\n",
        p.version, p.freebsd_version, p.arch
    )
}

/// `$CARGO_HOME`, else `~/.cargo`, from those two variables.
fn cargo_home(
    cargo_home: Option<std::ffi::OsString>,
    home: Option<std::ffi::OsString>,
) -> Option<PathBuf> {
    cargo_home
        .map(PathBuf::from)
        .or_else(|| home.map(|h| PathBuf::from(h).join(".cargo")))
}

/// `--remap-path-prefix` pairs that make the binaries independent of where
/// they were built. Stage 1 builds in a scratch checkout against the
/// crates.io registry; stage 2 builds in [`INSTALLED_SOURCE`] against the
/// copy `cargo vendor --versioned-dirs` put in its `vendor/`. Both name a
/// crate's sources `<name>-<version>`, so mapping the repository onto
/// [`INSTALLED_SOURCE`] and every registry source directory onto its
/// `vendor/` gives both builds the same embedded paths (panic locations,
/// debug info). Rustc applies the last matching pair, so the registry,
/// which may live inside the repository's parent, comes after the repository.
pub fn path_remaps(repo: &Path, cargo_home: Option<&Path>) -> Vec<(String, String)> {
    let mut v = vec![(unix(repo), INSTALLED_SOURCE.to_string())];
    let vendor = format!("{INSTALLED_SOURCE}/vendor");
    if let Some(home) = cargo_home {
        let mut indexes: Vec<PathBuf> = std::fs::read_dir(home.join("registry/src"))
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.is_dir())
            .collect();
        indexes.sort();
        v.extend(indexes.iter().map(|p| (unix(p), vendor.clone())));
    }
    v
}

/// `cargo --config` value carrying the remaps as `build.rustflags`
/// (`Runner` passes no environment, and argv keeps the build visible in
/// dry runs).
pub fn rustflags_config(remaps: &[(String, String)]) -> String {
    let flags: Vec<String> = remaps
        .iter()
        .map(|(from, to)| {
            toml::Value::String(format!("--remap-path-prefix={from}={to}")).to_string()
        })
        .collect();
    format!("build.rustflags=[{}]", flags.join(", "))
}

/// `built_at`: `SOURCE_DATE_EPOCH` when set (reproducible builds), else now.
pub fn build_time(source_date_epoch: Option<&str>) -> String {
    source_date_epoch
        .and_then(|s| s.trim().parse::<u64>().ok())
        .map(format_utc)
        .unwrap_or_else(now_utc)
}

/// `YYYY-MM-DDTHH:MM:SSZ` without pulling in a date crate.
pub fn now_utc() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    format_utc(secs)
}

pub fn format_utc(secs: u64) -> String {
    let days = secs / 86_400;
    let rem = secs % 86_400;
    let (h, m, s) = (rem / 3600, (rem % 3600) / 60, rem % 60);
    // Howard Hinnant's civil_from_days.
    let z = days as i64 + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let mo = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if mo <= 2 { y + 1 } else { y };
    format!("{y:04}-{mo:02}-{d:02}T{h:02}:{m:02}:{s:02}Z")
}

#[cfg(test)]
mod tests {
    use super::*;
    use juanitos_core::sys::MockRunner;

    #[test]
    fn vendored_config_keeps_the_repo_aliases() {
        let c = vendored_cargo_config("[alias]\nxtask = \"run --package xtask --\"\n");
        assert!(c.starts_with("[alias]\nxtask"));
        assert!(c.contains("\n\n[source.crates-io]\nreplace-with = \"vendored-sources\"\n"));
        assert!(c.ends_with("directory = \"vendor\"\n"));
        assert!(vendored_cargo_config("").starts_with("[source.crates-io]"));
        // Idempotent: a dom0 rebuilding itself starts from the vendored copy
        // (found by comparing stage-1 and stage-2 tarballs: the only
        // unintended difference was a second pair of [source] tables).
        let again = vendored_cargo_config(&c);
        assert_eq!(again, c);
        assert_eq!(again.matches("[source.crates-io]").count(), 1);
    }

    #[test]
    fn binaries_are_built_with_the_installed_paths() {
        let s = Scratch::new("remap");
        let home = s.0.join("cargo");
        let index = home.join("registry/src/index.crates.io-1949cf8c6b5b557f");
        std::fs::create_dir_all(index.join("toml-0.8.23")).unwrap();
        s.put("cargo/registry/src/stray-file", b"");
        let remaps = path_remaps(Path::new("/root/juanitos"), Some(&home));
        assert_eq!(
            remaps,
            vec![
                ("/root/juanitos".into(), INSTALLED_SOURCE.into()),
                (unix(&index), format!("{INSTALLED_SOURCE}/vendor")),
            ]
        );
        // No registry (a vendored stage-2 tree, or no cargo home at all).
        let only_repo = vec![("/r".to_string(), INSTALLED_SOURCE.to_string())];
        assert_eq!(
            path_remaps(Path::new("/r"), Some(&s.0.join("none"))),
            only_repo
        );
        assert_eq!(path_remaps(Path::new("/r"), None), only_repo);

        let cfg = rustflags_config(&[("/a".into(), "/b".into()), ("/c d".into(), "/e\"".into())]);
        assert!(
            cfg.starts_with(r#"build.rustflags=["--remap-path-prefix=/a=/b", "#),
            "{cfg}"
        );
        // What cargo will parse, quotes in paths included.
        let parsed: toml::Table = toml::from_str(&cfg.replacen("build.", "", 1)).unwrap();
        assert_eq!(
            parsed["rustflags"].as_array().unwrap()[1].as_str(),
            Some("--remap-path-prefix=/c d=/e\"")
        );

        // Every cargo build carries them.
        let m = MockRunner::new();
        let profile = Profile::default();
        let b = Builder {
            fs: FsOps::new(true),
            ..real_builder(&m, &profile, Path::new("/x"))
        };
        b.bins().unwrap();
        let builds: Vec<String> = m
            .calls()
            .into_iter()
            .filter(|c| c.starts_with("cargo build"))
            .collect();
        assert_eq!(builds.len(), 1 + UEFI_CRATES.len());
        for c in &builds {
            assert!(
                c.contains(
                    "build.rustflags=[\"--remap-path-prefix=/x/repo=/usr/local/src/juanitos\""
                ),
                "{c}"
            );
        }
    }

    #[test]
    fn build_time_honours_source_date_epoch() {
        assert_eq!(build_time(Some("951782400")), "2000-02-29T00:00:00Z");
        assert_eq!(build_time(Some(" 0\n")), "1970-01-01T00:00:00Z");
        for unset in [None, Some(""), Some("yesterday")] {
            assert!(build_time(unset).starts_with("20"), "{unset:?}");
        }
    }

    #[test]
    fn utc_formatting() {
        assert_eq!(format_utc(0), "1970-01-01T00:00:00Z");
        assert_eq!(format_utc(951_782_400), "2000-02-29T00:00:00Z");
        assert_eq!(format_utc(1_767_225_599), "2025-12-31T23:59:59Z");
    }

    #[test]
    fn iso_arguments_mirror_mkisoimages() {
        let p = Profile::default();
        let args = iso_args(
            &p,
            Path::new("/w/rootfs"),
            Path::new("/w/efiboot.img"),
            Path::new("/w/out.iso"),
            true,
        );
        let joined = args.join(" ");
        assert!(
            joined.starts_with("-t cd9660 -o bootimage=i386;/w/rootfs/boot/cdboot -o no-emul-boot")
        );
        assert!(
            joined.contains("-o bootimage=i386;/w/efiboot.img -o no-emul-boot -o platformid=efi")
        );
        assert!(joined.contains("-o label=JUANITOS"));
        assert!(joined.ends_with("/w/out.iso /w/rootfs"));

        let no_bios = iso_args(
            &p,
            Path::new("/w/rootfs"),
            Path::new("/w/efiboot.img"),
            Path::new("/w/out.iso"),
            false,
        );
        assert!(!no_bios.join(" ").contains("cdboot"));
    }

    #[test]
    fn dry_run_pipeline_issues_expected_commands() {
        let profile = Profile::default();
        let m = MockRunner::new();
        let b = Builder {
            runner: &m,
            fs: FsOps::new(true),
            profile: &profile,
            repo: PathBuf::from("/repo"),
            work: PathBuf::from("/work"),
            bins: PathBuf::from("/repo/target/release"),
            firewall_image: None,
            boot_efi: Some(PathBuf::from("/repo/target/uefi/jos-boot.efi")),
            hv_efi: None,
            chain_object: None,
            installed_root: PathBuf::from("/nonexistent"),
        };
        b.bins().unwrap();
        b.rootfs_build().unwrap();
        b.pack().unwrap();
        b.iso_build().unwrap();
        let calls = m.calls();
        let has = |s: &str| calls.iter().any(|c| c.contains(s));
        assert!(has(
            "cargo build --release --workspace --manifest-path /repo/Cargo.toml"
        ));
        assert!(has(
            "cargo build --release --manifest-path /repo/crates/jos-boot/Cargo.toml \
             --target x86_64-unknown-uefi --target-dir /repo/target/uefi"
        ));
        assert!(has("--manifest-path /repo/crates/jos-firewall/Cargo.toml"));
        assert!(has("volume_label=JOSFW"));
        assert!(has("tar -xpf /work/dist/base.txz -C /work/rootfs --unlink"));
        assert!(has("mount -t devfs devfs /work/rootfs/dev"));
        assert!(has("pkg -c /work/rootfs bootstrap -y"));
        assert!(has("pkg -c /work/rootfs update -f"));
        assert!(has("pkg -c /work/rootfs install -y pkg edk2-bhyve"));
        assert!(has("etdump --format shell /work/"));
        assert!(has("truncate -s 32768 /work/"));
        assert!(has(
            "mkimg -s gpt --capacity 32768 -b /work/rootfs/boot/pmbr"
        ));
        assert!(has("bs=32k count=1 conv=notrunc"));
        assert!(has("bs=512 skip=0 seek=0 count=64 conv=notrunc"));
        // A fresh chroot has no catalogue: update must precede install.
        let update = calls.iter().position(|c| c.contains("update -f")).unwrap();
        let install = calls
            .iter()
            .position(|c| c.contains("install -y pkg edk2-bhyve"))
            .unwrap();
        assert!(update < install);
        assert!(has("umount /work/rootfs/dev"));
        assert!(has("cargo vendor"));
        assert!(has(
            "tar -C /work/rootfs -cJf /work/juanitos-dom0.txz --options xz:threads=0 --numeric-owner ."
        ));
        assert!(has("makefs -t msdos"));
        assert!(has("makefs -t cd9660"));
        assert!(has("JuanitOS-"));
        assert!(has(
            "fetch -o /work/images/fbsd15-net.checksums https://download.freebsd.org/"
        ));
    }

    #[test]
    fn kernel_splash_has_two_lit_stages() {
        let card = kernel_splash_card();
        assert_eq!(card.width(), jos_gfx::CARD_WIDTH);
        let png = jos_gfx::png::encode(&card).unwrap();
        assert!(png.starts_with(b"\x89PNG"));
    }

    #[test]
    fn the_shutdown_splash_is_the_same_card_going_down() {
        let boot = kernel_splash_card();
        let down = kernel_shutdown_card();
        assert_eq!((down.width(), down.height()), (boot.width(), boot.height()));
        // Same icons lit, but the status line reads SHUTTING DOWN instead
        // of STARTING STORAGE.
        assert_ne!(down.pixels(), boot.pixels());
    }

    #[test]
    fn both_kernel_splashes_are_installed() {
        let s = Scratch::new("splash");
        let profile = Profile::default();
        let m = MockRunner::new();
        let b = real_builder(&m, &profile, &s.0);
        b.install_splash().unwrap();
        let boot = b
            .rootfs()
            .join(dom0::BOOT_SPLASH_PNG.trim_start_matches('/'));
        let down = b
            .rootfs()
            .join(dom0::SHUTDOWN_SPLASH_PNG.trim_start_matches('/'));
        let (boot, down) = (std::fs::read(boot).unwrap(), std::fs::read(down).unwrap());
        assert!(boot.starts_with(b"\x89PNG") && down.starts_with(b"\x89PNG"));
        assert_ne!(boot, down);
    }

    #[test]
    fn release_info_defaults_to_stage_one_on_freebsd() {
        let profile = Profile::default();
        let m = MockRunner::new();
        let b = Builder {
            runner: &m,
            fs: FsOps::new(true),
            profile: &profile,
            repo: PathBuf::from("/repo"),
            work: PathBuf::from("/work"),
            bins: PathBuf::from("/bins"),
            firewall_image: None,
            boot_efi: None,
            hv_efi: None,
            chain_object: None,
            installed_root: PathBuf::from("/nonexistent"),
        };
        let info = b.release_info();
        // The test host is not a JuanitOS dom0.
        assert_eq!(info.built_on, "freebsd");
        assert_eq!(info.stage, 1);
        assert!(info.packages.contains(&"seatd".to_string()));
    }

    #[test]
    fn stage_two_inherits_installed_stage1_artifacts() {
        let tmp = std::env::temp_dir().join(format!("jos-stage2-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let root = tmp.join("root");
        let profile = Profile::default();
        let m = MockRunner::new();
        let mut b = Builder {
            runner: &m,
            fs: FsOps::new(true),
            profile: &profile,
            repo: tmp.join("repo"),
            work: tmp.join("work"),
            bins: tmp.join("bins"),
            firewall_image: None,
            boot_efi: None,
            hv_efi: None,
            chain_object: None,
            installed_root: root.clone(),
        };
        // Nothing built, nothing installed: ship without them.
        assert_eq!(b.boot_efi(), None);
        assert_eq!(b.hv_efi(), None);
        assert_eq!(b.firewall_image(), None);
        assert_eq!(b.chain_object(), None);

        // The running dom0's copies are the fallback ...
        let efi = root.join(dom0::JOS_BOOT_EFI.trim_start_matches('/'));
        let hv = root.join(dom0::JOS_HV_EFI.trim_start_matches('/'));
        let img = root.join(dom0::FIREWALL_IMAGE.trim_start_matches('/'));
        let obj = root.join(dom0::VENTOY_CHAIN_OBJ.trim_start_matches('/'));
        for p in [&efi, &hv, &img, &obj] {
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, b"x").unwrap();
        }
        assert_eq!(b.boot_efi(), Some(efi));
        assert_eq!(b.hv_efi(), Some(hv));
        assert_eq!(b.firewall_image(), Some(img));
        assert_eq!(b.chain_object(), Some(obj));

        // ... behind what this build produced ...
        let built = b.uefi_release_dir().join("jos-boot.efi");
        std::fs::create_dir_all(built.parent().unwrap()).unwrap();
        std::fs::write(&built, b"y").unwrap();
        assert_eq!(b.boot_efi(), Some(built));

        // ... and an explicit flag wins over both.
        b.boot_efi = Some(PathBuf::from("/flag/jos-boot.efi"));
        assert_eq!(b.boot_efi(), Some(PathBuf::from("/flag/jos-boot.efi")));
        b.hv_efi = Some(PathBuf::from("/flag/jos-hv.efi"));
        assert_eq!(b.hv_efi(), Some(PathBuf::from("/flag/jos-hv.efi")));
        b.chain_object = Some(PathBuf::from("/flag/jos_ventoy_chain.o"));
        assert_eq!(
            b.chain_object(),
            Some(PathBuf::from("/flag/jos_ventoy_chain.o"))
        );
        let _ = std::fs::remove_dir_all(&tmp);
    }

    use crate::profile::Source;
    use juanitos_core::sys::CmdOutput;

    /// A scratch directory removed on drop.
    struct Scratch(PathBuf);

    impl Scratch {
        fn new(tag: &str) -> Self {
            let dir =
                std::env::temp_dir().join(format!("jos-builder-{tag}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            Scratch(dir)
        }

        fn put(&self, rel: &str, content: &[u8]) -> PathBuf {
            let p = self.0.join(rel);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(&p, content).unwrap();
            p
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// A builder working for real inside `dir` (repo, work, bins and the
    /// installed root all underneath it), host commands mocked.
    fn real_builder<'a>(runner: &'a dyn Runner, profile: &'a Profile, dir: &Path) -> Builder<'a> {
        Builder {
            runner,
            fs: FsOps::new(false),
            profile,
            repo: dir.join("repo"),
            work: dir.join("work"),
            bins: dir.join("bins"),
            firewall_image: None,
            boot_efi: None,
            hv_efi: None,
            chain_object: None,
            installed_root: dir.join("root"),
        }
    }

    /// FreeBSD's VM image and the shipped templates' checksum lists under
    /// `rel` (an image cache), verified; returns the image's name.
    fn cached_images(s: &Scratch, rel: &str) -> &'static str {
        let file = template::find("fbsd15-net").unwrap().image_file();
        let sum = juanitos_core::release::sha256_bytes(b"image");
        s.put(&format!("{rel}/{file}"), b"image");
        for name in SHIPPED_TEMPLATES {
            s.put(
                &format!("{rel}/{name}.checksums"),
                format!("SHA256 ({file}) = {sum}\n").as_bytes(),
            );
        }
        file
    }

    #[test]
    fn template_images_come_from_the_cache_the_dom0_or_the_network() {
        let s = Scratch::new("images");
        let profile = Profile::default();
        let dst = s.0.join("medium");
        let shipped = |m: &MockRunner| {
            let _ = std::fs::remove_dir_all(&dst);
            real_builder(m, &profile, &s.0).ship_template_images(&dst);
            let mut names: Vec<String> = std::fs::read_dir(&dst)
                .into_iter()
                .flatten()
                .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
                .collect();
            names.sort();
            names
        };

        // Stage 2: the running dom0's cache, copied into the build's.
        let file = cached_images(&s, "root/var/cache/juanitos/images");
        let m = MockRunner::new();
        let all = [
            file.to_string(),
            "fbsd15-dev.checksums".to_string(),
            "fbsd15-net.checksums".to_string(),
        ];
        assert_eq!(shipped(&m), all);
        assert_eq!(m.calls(), Vec::<String>::new());
        assert_eq!(std::fs::read(dst.join(file)).unwrap(), b"image");
        assert!(s.0.join("work/images").join(file).is_file());

        // The build's cache alone does as well.
        std::fs::remove_dir_all(s.0.join("root")).unwrap();
        assert_eq!(shipped(&m), all);

        // A corrupt image is left out, with a warning.
        s.put(&format!("work/images/{file}"), b"tampered");
        assert_eq!(shipped(&m), Vec::<String>::new());

        // Nothing cached: downloaded (the mock writes nothing, so the
        // checksum list cannot be read and the image is left out).
        std::fs::remove_dir_all(s.0.join("work")).unwrap();
        assert_eq!(shipped(&m), Vec::<String>::new());
        let freebsd = "https://download.freebsd.org/releases/VM-IMAGES/15.1-RELEASE/amd64/Latest";
        assert!(m.calls().contains(&format!(
            "fetch -o {} {freebsd}/CHECKSUM.SHA256",
            unix(&s.0.join("work/images/fbsd15-net.checksums"))
        )));

        // The dom0's copy cannot go into the build's cache.
        cached_images(&s, "root/var/cache/juanitos/images");
        std::fs::create_dir_all(s.0.join("work/images/fbsd15-net.checksums")).unwrap();
        std::fs::create_dir_all(s.0.join("work/images/fbsd15-dev.checksums")).unwrap();
        assert_eq!(shipped(&m), Vec::<String>::new());
    }

    #[test]
    fn downloads_fall_back_from_fetch_to_curl() {
        let profile = Profile::default();
        let dst = Path::new("/w/MANIFEST");
        let curl = "curl -fL -o /w/MANIFEST https://m/MANIFEST";

        let m = MockRunner::new().respond("fetch", &[], CmdOutput::failed(127, "not found"));
        let b = real_builder(&m, &profile, Path::new("/nonexistent"));
        b.download("https://m/MANIFEST", dst).unwrap();
        assert_eq!(
            m.calls(),
            vec![
                "fetch -o /w/MANIFEST https://m/MANIFEST".to_string(),
                curl.into()
            ]
        );

        // fetch(1) is missing on Linux: the runner cannot start it.
        let m = MockRunner::new().missing("fetch");
        let b = real_builder(&m, &profile, Path::new("/nonexistent"));
        b.download("https://m/MANIFEST", dst).unwrap();
        assert_eq!(m.calls()[1..], [curl.to_string()]);

        // fetch exists but the download failed: no second try with curl.
        let m = MockRunner::new().respond("fetch", &[], CmdOutput::failed(1, "404 Not Found"));
        let b = real_builder(&m, &profile, Path::new("/nonexistent"));
        let err = b.download("https://m/MANIFEST", dst).unwrap_err();
        assert!(err.to_string().contains("404 Not Found"), "{err}");
        assert_eq!(m.calls().len(), 1);

        let m = MockRunner::new()
            .respond("fetch", &[], CmdOutput::failed(127, ""))
            .respond("curl", &[], CmdOutput::failed(22, "HTTP 500"));
        let b = real_builder(&m, &profile, Path::new("/nonexistent"));
        let err = b.download("https://m/MANIFEST", dst).unwrap_err();
        assert!(format!("{err:#}").contains("downloading https://m/MANIFEST"));
    }

    #[test]
    fn fetch_checks_the_sets_against_the_manifest() {
        let s = Scratch::new("fetch");
        let profile = Profile::default();
        let m = MockRunner::new();
        let b = real_builder(&m, &profile, &s.0);
        let base = s.put("work/dist/base.txz", b"base");
        let kernel = s.put("work/dist/kernel.txz", b"kernel");
        let line = |p: &Path| {
            format!(
                "{}\t{}\t1\tset\t\"Set\"\ton\n",
                p.file_name().unwrap().to_string_lossy(),
                sha256_file(p).unwrap()
            )
        };
        let manifest = format!("{}{}", line(&base), line(&kernel));
        s.put("work/dist/MANIFEST", manifest.as_bytes());

        // Sets already there are not downloaded again; only the MANIFEST is.
        b.fetch().unwrap();
        assert_eq!(m.calls().len(), 1);
        assert!(m.calls()[0].ends_with("/amd64/15.1-RELEASE/MANIFEST"));

        std::fs::write(&kernel, b"tampered").unwrap();
        assert!(b.fetch().is_err(), "a modified set is refused");

        s.put("work/dist/MANIFEST", line(&base).as_bytes());
        let err = b.fetch().unwrap_err();
        assert!(err.to_string().contains("kernel.txz not listed"), "{err}");
    }

    #[test]
    fn uefi_builds_are_best_effort() {
        let s = Scratch::new("bins");
        let profile = Profile::default();
        let m = MockRunner::new().respond(
            "cargo",
            &["build", "--release", "--manifest-path"],
            CmdOutput::failed(101, "error[E0463]: can't find crate for `core`"),
        );
        let b = real_builder(&m, &profile, &s.0);
        b.bins().unwrap();
        let calls = m.calls();
        assert_eq!(
            calls.iter().filter(|c| c.contains(UEFI_TARGET)).count(),
            UEFI_CRATES.len()
        );
        // No jos-firewall.efi was produced, so no firewall image either.
        assert!(!calls.iter().any(|c| c.starts_with("makefs")), "{calls:?}");

        // The host workspace itself is not optional.
        let m = MockRunner::new().respond(
            "cargo",
            &["build", "--release", "--workspace"],
            CmdOutput::failed(101, "error"),
        );
        let b = real_builder(&m, &profile, &s.0);
        assert!(b.bins().is_err());
        assert_eq!(m.calls().len(), 1);
    }

    #[test]
    fn the_chain_reader_is_built_for_the_kernel_target() {
        let s = Scratch::new("chain");
        let profile = Profile::default();
        let m = MockRunner::new();
        let b = real_builder(&m, &profile, &s.0);
        let obj = b.chain_object_path();
        s.put(
            obj.strip_prefix(&s.0).unwrap().to_str().unwrap(),
            b"from an earlier build",
        );
        b.bins().unwrap();
        // `cargo` is mocked: the earlier object is gone, nothing replaced it.
        assert!(!obj.exists());
        let calls = m.calls();
        let rustc = calls.last().unwrap();
        assert_eq!(
            rustc,
            &format!(
                "cargo rustc --release --manifest-path {} --package jos-ventoy-chain \
                 --target x86_64-unknown-none --target-dir {} --config {} -- \
                 -C relocation-model=static -C force-unwind-tables=no --emit obj={}",
                unix(&s.0.join("repo/Cargo.toml")),
                unix(&s.0.join("repo/target/kernel")),
                juanitos_core::sys::shell_quote(&rustflags_config(&path_remaps(
                    &b.repo,
                    cargo_home(std::env::var_os("CARGO_HOME"), std::env::var_os("HOME")).as_deref()
                ))),
                unix(&obj)
            )
        );

        // Without the target the build goes on.
        let m = MockRunner::new().respond(
            "cargo",
            &["rustc"],
            CmdOutput::failed(101, "error[E0463]: can't find crate for `core`"),
        );
        real_builder(&m, &profile, &s.0).bins().unwrap();

        // A stale object that cannot be removed.
        std::fs::create_dir_all(&obj).unwrap();
        assert!(b.bins().is_err());
    }

    #[test]
    fn optional_packages_may_fail_required_ones_may_not() {
        let profile = Profile::default();
        let (required, optional) = profile.package_sets();
        let failing = |name: &str| {
            MockRunner::new().respond(
                "env",
                &[
                    "ASSUME_ALWAYS_YES=yes",
                    "pkg",
                    "-c",
                    "/work/rootfs",
                    "install",
                    "-y",
                    name,
                ],
                CmdOutput::failed(1, "no such package"),
            )
        };
        let dry = |m: &MockRunner| {
            Builder {
                fs: FsOps::new(true),
                work: PathBuf::from("/work"),
                ..real_builder(m, &profile, Path::new("/x"))
            }
            .install_packages()
        };

        let m = failing(optional.first().unwrap());
        dry(&m).unwrap();
        assert!(m.calls().iter().any(|c| c.contains("clean -ay")));

        let m = failing(required.first().unwrap());
        assert!(dry(&m).is_err());
        let calls = m.calls();
        assert!(!calls.iter().any(|c| c.contains("clean -ay")));
        // devfs is unmounted whatever happened inside the chroot.
        assert_eq!(calls.last().unwrap(), "umount /work/rootfs/dev");
    }

    #[test]
    fn repositories_follow_the_profile() {
        // Default profile: FreeBSD's quarterly branch, no local repository:
        // nothing to write.
        let s = Scratch::new("repos");
        let profile = Profile::default();
        let m = MockRunner::new();
        real_builder(&m, &profile, &s.0)
            .install_repositories()
            .unwrap();
        assert!(!s.0.join("work/rootfs").exists());

        // `latest` is written as an override of /etc/pkg/FreeBSD.conf.
        let mut profile = Profile::default();
        profile.packages.repo = "latest".into();
        profile.packages.local_repo = Some("cosmic/repo".into());
        let b = real_builder(&m, &profile, &s.0);
        b.install_repositories().unwrap();
        let conf = std::fs::read_to_string(
            s.0.join("work/rootfs")
                .join(dom0::FREEBSD_REPO_CONF.trim_start_matches('/')),
        )
        .unwrap();
        assert!(conf.contains("/latest\""));
        // No catalogue in the local repository yet: skipped with a warning.
        assert!(!s
            .0
            .join("work/rootfs")
            .join(dom0::COSMIC_REPO_CONF.trim_start_matches('/'))
            .exists());

        // Stage 2: no build VM output, but the running dom0 was installed
        // with the repository; it is handed on.
        let installed =
            s.0.join("root")
                .join(dom0::COSMIC_REPO_DIR.trim_start_matches('/'));
        s.put(
            "root/usr/local/share/juanitos/pkg/packagesite.pkg",
            b"catalogue",
        );
        s.put(
            "root/usr/local/share/juanitos/pkg/cosmic-term-1.10.0.pkg",
            b"pkg",
        );
        assert!(installed.join("packagesite.pkg").is_file());
        b.install_repositories().unwrap();
        let root = s.0.join("work/rootfs");
        let shipped = root.join(dom0::COSMIC_REPO_DIR.trim_start_matches('/'));
        assert!(shipped.join("cosmic-term-1.10.0.pkg").is_file());

        // With a catalogue in the profile's directory, that one wins.
        s.put("repo/cosmic/repo/packagesite.pkg", b"catalogue");
        s.put("repo/cosmic/repo/cosmic-comp-1.10.0.pkg", b"pkg");
        b.install_repositories().unwrap();
        assert!(shipped.join("cosmic-comp-1.10.0.pkg").is_file());
        let conf =
            std::fs::read_to_string(root.join(dom0::COSMIC_REPO_CONF.trim_start_matches('/')))
                .unwrap();
        assert!(conf.contains("file:///usr/local/share/juanitos/pkg"));

        // A bad branch is refused before anything runs.
        profile.packages.repo = "nightly".into();
        assert!(real_builder(&m, &profile, &s.0)
            .install_repositories()
            .is_err());
    }

    #[test]
    fn install_needs_the_release_binaries() {
        let s = Scratch::new("nobins");
        let profile = Profile::default();
        let m = MockRunner::new();
        let err = real_builder(&m, &profile, &s.0)
            .install_juanitos()
            .unwrap_err();
        assert!(err.to_string().contains("run `jos-release bins`"), "{err}");
        assert!(!s.0.join("work/rootfs").exists(), "nothing written");
    }

    #[test]
    fn the_dom0_ships_the_boot_watch_when_it_builds() {
        let s = Scratch::new("bootwatch");
        let profile = Profile {
            source: Source {
                include: false,
                vendor: false,
            },
            ..Profile::default()
        };
        for bin in dom0::BINARIES {
            s.put(&format!("bins/{bin}"), b"elf");
        }
        s.put(
            "repo/freebsd/jos_bootwatch/Makefile",
            b"KMOD=jos_bootwatch\n",
        );
        s.put("root/usr/src/sys/conf/kmod.mk", b"");
        // `make` is mocked: the module it would build.
        s.put("repo/freebsd/jos_bootwatch/jos_bootwatch.ko", b"\x7fELF");
        let root = s.0.join("work/rootfs");
        let (conf_path, conf) = dom0::bootwatch_loader_conf();
        let conf_path = root.join(conf_path.trim_start_matches('/'));

        let m = MockRunner::new();
        real_builder(&m, &profile, &s.0).install_juanitos().unwrap();
        assert_eq!(
            std::fs::read(root.join("boot/modules/jos_bootwatch.ko")).unwrap(),
            b"\x7fELF"
        );
        assert_eq!(std::fs::read_to_string(&conf_path).unwrap(), conf);
        let calls = m.calls();
        assert!(calls.contains(&format!(
            "make -C {} SYSDIR={}",
            unix(&s.0.join("work/jos_bootwatch")),
            unix(&s.0.join("root/usr/src/sys"))
        )));
        assert!(calls.contains(&format!("kldxref {}", unix(&root.join("boot/modules")))));

        // A failed build costs the module and its loader line, not the dom0.
        std::fs::remove_dir_all(&root).unwrap();
        let m = MockRunner::new().respond("make", &[], CmdOutput::failed(2, "cc: error"));
        real_builder(&m, &profile, &s.0).install_juanitos().unwrap();
        assert!(!conf_path.exists());
        assert!(!root.join("boot/modules/jos_bootwatch.ko").exists());
    }

    #[test]
    fn the_dom0_ships_the_drm_drivers_when_they_build() {
        let s = Scratch::new("vmsvga");
        let mut profile = Profile {
            source: Source {
                include: false,
                vendor: false,
            },
            ..Profile::default()
        };
        for bin in dom0::BINARIES {
            s.put(&format!("bins/{bin}"), b"elf");
        }
        for name in [dom0::VMSVGA_MODULE, dom0::EFIFB_MODULE] {
            s.put(&format!("repo/freebsd/{name}/Makefile"), b"KMOD=x\n");
            // `make` is mocked: the module it would build.
            s.put(&format!("repo/freebsd/{name}/{name}.ko"), name.as_bytes());
        }
        s.put("root/usr/src/sys/conf/kmod.mk", b"");
        let tarball = pinned(&s, &mut profile.drm_kmod);
        let work = s.0.join("work");
        let module = work.join("rootfs/boot/modules/jos_vmsvga.ko");
        let efifb = work.join("rootfs/boot/modules/jos_efifb.ko");
        let install = |m: &MockRunner, profile: &Profile| {
            let _ = std::fs::remove_dir_all(work.join("rootfs"));
            real_builder(m, profile, &s.0).install_juanitos().unwrap();
        };

        let m = MockRunner::new();
        install(&m, &profile);
        assert_eq!(std::fs::read(&module).unwrap(), b"jos_vmsvga");
        assert_eq!(std::fs::read(&efifb).unwrap(), b"jos_efifb");
        let top = "drm-kmod-drm_v6.12.110_1";
        let members: Vec<String> = DRM_KMOD_MEMBERS
            .iter()
            .map(|m| format!("{top}/{m}"))
            .collect();
        let calls = m.calls();
        assert!(
            calls.contains(&format!(
                "tar -xf {} -C {} {}",
                unix(&tarball),
                unix(&work),
                members.join(" ")
            )),
            "{calls:?}"
        );
        assert!(calls.contains(&format!(
            "make -C {} SYSDIR={} DRMKMOD={} KMSFB={}",
            unix(&work.join("jos_vmsvga")),
            unix(&s.0.join("root/usr/src/sys")),
            unix(&work.join(top)),
            unix(&s.0.join("repo/freebsd/jos_kmsfb"))
        )));
        assert!(calls
            .iter()
            .any(|c| c.starts_with(&format!("make -C {} ", unix(&work.join("jos_efifb"))))));
        assert!(calls.contains(&format!(
            "kldxref {}",
            unix(&work.join("rootfs/boot/modules"))
        )));

        // A failed build, or a tarball that is not the pinned one, costs
        // the driver and not the dom0.
        install(
            &MockRunner::new().respond("make", &[], CmdOutput::failed(2, "cc: error")),
            &profile,
        );
        assert!(!module.exists() && !efifb.exists());
        std::fs::write(&tarball, b"tampered").unwrap();
        let m = MockRunner::new();
        install(&m, &profile);
        assert!(!module.exists() && !efifb.exists());
        assert!(!m.calls().iter().any(|c| c.starts_with("make ")));
    }

    #[test]
    fn source_tree_and_vendoring_follow_the_profile() {
        let run = |include: bool, vendor: bool| {
            let profile = Profile {
                source: Source { include, vendor },
                ..Profile::default()
            };
            let m = MockRunner::new();
            let b = Builder {
                fs: FsOps::new(true),
                firewall_image: Some(PathBuf::from("/fw.img")),
                ..real_builder(&m, &profile, Path::new("/x"))
            };
            b.install_juanitos().unwrap();
            m.calls()
                .iter()
                .filter(|c| c.starts_with("cargo vendor"))
                .count()
        };
        assert_eq!(run(true, true), 1);
        assert_eq!(run(true, false), 0);
        assert_eq!(run(false, true), 0);
    }

    /// Found by the stage-2 rebuild on the nested dom0: its source tree had
    /// `vendor` as a symbolic link and the UEFI crates' build output, and
    /// both ended up in the new root (the link followed by `cargo vendor`).
    #[cfg(unix)]
    #[test]
    fn the_source_copy_leaves_build_output_and_old_vendoring_behind() {
        let s = Scratch::new("source");
        s.put("repo/Cargo.toml", b"[workspace]\n");
        s.put("repo/.cargo/config.toml", b"[alias]\nxtask = \"run\"\n");
        s.put("repo/crates/jos-boot/src/main.rs", b"fn main() {}\n");
        s.put("repo/crates/jos-boot/target/big.efi", b"x");
        s.put("repo/crates/jos-firewall/target/big.efi", b"x");
        s.put("repo/target/release/jos", b"x");
        s.put("repo/work/dom0.qcow2", b"x");
        s.put("elsewhere/vendor/adler2/Cargo.toml", b"x");
        std::os::unix::fs::symlink(s.0.join("elsewhere/vendor"), s.0.join("repo/vendor")).unwrap();

        let profile = Profile::default();
        let m = MockRunner::new();
        let b = real_builder(&m, &profile, &s.0);
        b.install_source().unwrap();
        let dst = b.rootfs().join("usr/local/src/juanitos");
        assert!(dst.join("crates/jos-boot/src/main.rs").is_file());
        for gone in [
            "crates/jos-boot/target",
            "crates/jos-firewall/target",
            "target",
            "work",
            "vendor",
        ] {
            assert!(
                std::fs::symlink_metadata(dst.join(gone)).is_err(),
                "{gone} copied"
            );
        }
        assert_eq!(
            m.calls(),
            vec![format!(
                "cargo vendor --versioned-dirs --manifest-path {0}/Cargo.toml {0}/vendor",
                unix(&dst)
            )]
        );
        let config = std::fs::read_to_string(dst.join(".cargo/config.toml")).unwrap();
        assert!(config.starts_with("[alias]") && config.contains("vendored-sources"));

        // Without `cargo vendor` the existing vendor/ is all there is: keep it.
        assert!(!source_excludes(true).iter().all(|e| e != "vendor"));
        assert!(source_excludes(false).iter().all(|e| e != "vendor"));
    }

    #[test]
    fn pack_writes_the_tarball_manifest() {
        let s = Scratch::new("pack");
        let profile = Profile::default();
        let m = MockRunner::new();
        let b = real_builder(&m, &profile, &s.0);
        let tarball = s.put("work/juanitos-dom0.txz", b"not really xz");
        b.pack().unwrap();
        let manifest = std::fs::read_to_string(b.manifest()).unwrap();
        assert!(
            manifest.contains(&sha256_file(&tarball).unwrap()),
            "{manifest}"
        );
        assert!(manifest.contains(dom0::DIST_TARBALL));
        assert!(m.calls()[0].starts_with("tar -C "));
    }

    #[test]
    fn iso_build_records_the_checksum() {
        let s = Scratch::new("iso");
        let profile = Profile::default();
        let m = MockRunner::new();
        let b = real_builder(&m, &profile, &s.0);
        s.put("work/juanitos-dom0.txz", b"tarball");
        s.put("work/MANIFEST", b"manifest");
        s.put(
            &format!("work/rootfs/{}", dom0::LOADER_EFI.trim_start_matches('/')),
            b"loader",
        );
        // makefs is mocked: stand in for the image it would write.
        let iso = s.put(&format!("work/{}", profile.iso_name()), b"iso9660");
        b.iso_build().unwrap();

        let sum = std::fs::read_to_string(iso.with_extension("iso.sha256")).unwrap();
        assert_eq!(
            sum,
            format!("{}  {}\n", sha256_file(&iso).unwrap(), profile.iso_name())
        );
        let root = s.0.join("work/rootfs");
        let dist = root.join(dom0::DIST_DIR.trim_start_matches('/'));
        assert!(dist.join(dom0::DIST_TARBALL).is_file());
        assert!(root.join("etc/rc.local").is_file());
        // No jos-boot.efi anywhere: the ESP boots FreeBSD's loader. No
        // jos-hv.efi either: nothing under EFI/JUANITOS.
        let esp = s.0.join("work/efiboot");
        assert_eq!(
            std::fs::read(esp.join(dom0::ESP_DEFAULT)).unwrap(),
            b"loader"
        );
        assert!(!esp.join(dom0::ESP_HV).exists());
        // No boot/cdboot in the root: UEFI only.
        let cd = m
            .calls()
            .into_iter()
            .find(|c| c.contains("cd9660"))
            .unwrap();
        assert!(!cd.contains("cdboot"), "{cd}");
        // No boot/pmbr either: no hybrid boot area.
        assert!(!m.calls().iter().any(|c| c.starts_with("mkimg")));
    }

    #[test]
    fn the_live_iso_ships_geom_ventoy_when_it_builds() {
        let s = Scratch::new("ventoy");
        let profile = Profile::default();
        s.put("work/juanitos-dom0.txz", b"tarball");
        s.put("work/MANIFEST", b"manifest");
        s.put(&format!("work/{}", profile.iso_name()), b"iso9660");
        s.put(&format!("work/rootfs{}", dom0::LOADER_EFI), b"loader");
        s.put("repo/freebsd/geom_ventoy/Makefile", b"KMOD=geom_ventoy\n");
        s.put("root/usr/src/sys/conf/kmod.mk", b"");
        // `make` is mocked: the module it would build.
        s.put(
            "repo/freebsd/geom_ventoy/geom_ventoy.ko",
            &crate::ventoy::tests::fake_module(0x10000, 65536, true),
        );
        let m = MockRunner::new();
        let b = real_builder(&m, &profile, &s.0);
        b.iso_build().unwrap();

        let root = s.0.join("work/rootfs");
        let conf = std::fs::read_to_string(root.join("boot/loader.conf")).unwrap();
        assert!(conf.contains("geom_ventoy_load=\"YES\""), "{conf}");
        let mut shipped = std::fs::read(root.join("boot/kernel/geom_ventoy.ko")).unwrap();
        let before = shipped.clone();
        // Already patched to a page alignment: a second patch changes nothing.
        crate::ventoy::patch_module(&mut shipped).unwrap();
        assert_eq!(shipped, before);
        let calls = m.calls();
        assert!(calls.contains(&format!(
            "make -C {} SYSDIR={}",
            unix(&s.0.join("work/geom_ventoy")),
            unix(&s.0.join("root/usr/src/sys"))
        )));
        assert!(calls.iter().any(|c| c.starts_with("kldxref ")));
        // The installed system does not need it: the tarball was packed before.
        assert!(!calls.iter().any(|c| c.starts_with("tar ")));

        // With the chain reader built, the module links it in ...
        let obj = b.chain_object_path();
        let obj_rel = obj.strip_prefix(&s.0).unwrap().to_str().unwrap();
        let chain = crate::ventoy::tests::fake_object(&[crate::ventoy::CHAIN_ENTRY], &["panic"]);
        s.put(obj_rel, &chain);
        let m = MockRunner::new();
        real_builder(&m, &profile, &s.0).iso_build().unwrap();
        assert!(m.calls().contains(&format!(
            "make -C {} SYSDIR={} CHAIN_OBJ={}",
            unix(&s.0.join("work/geom_ventoy")),
            unix(&s.0.join("root/usr/src/sys")),
            unix(&obj)
        )));
        // ... unless the kernel could not load the module with it.
        s.put(
            obj_rel,
            &crate::ventoy::tests::fake_object(&[crate::ventoy::CHAIN_ENTRY], &["bob"]),
        );
        let m = MockRunner::new();
        real_builder(&m, &profile, &s.0).iso_build().unwrap();
        assert!(!m.calls().iter().any(|c| c.contains("CHAIN_OBJ")));
        assert!(conf.contains("geom_ventoy_load=\"YES\""), "{conf}");
        std::fs::remove_file(&obj).unwrap();

        // A module Ventoy could not fill is not shipped.
        s.put(
            "repo/freebsd/geom_ventoy/geom_ventoy.ko",
            &crate::ventoy::tests::fake_module(0x11000, 4096, true),
        );
        std::fs::remove_file(root.join("boot/kernel/geom_ventoy.ko")).unwrap();
        b.iso_build().unwrap();
        let conf = std::fs::read_to_string(root.join("boot/loader.conf")).unwrap();
        assert!(!conf.contains("geom_ventoy"), "{conf}");
        assert!(!root.join("boot/kernel/geom_ventoy.ko").exists());

        // Neither does a failed build stop the ISO.
        let m = MockRunner::new().respond("make", &[], CmdOutput::failed(2, "cc: error"));
        let b = real_builder(&m, &profile, &s.0);
        b.iso_build().unwrap();
        let conf = std::fs::read_to_string(root.join("boot/loader.conf")).unwrap();
        assert!(!conf.contains("geom_ventoy"), "{conf}");
    }

    /// The source tarball `t` under `work/dist`, with `t` naming its
    /// checksum.
    fn pinned(s: &Scratch, t: &mut Tarball) -> PathBuf {
        let tarball = s.put(&format!("work/dist/{}", t.tarball()), b"sources");
        t.sha256 = sha256_file(&tarball).unwrap();
        tarball
    }

    /// GRUB's tarball under `work/dist`, with the profile naming its
    /// checksum.
    fn grub_tarball(s: &Scratch, profile: &mut Profile) -> PathBuf {
        pinned(s, &mut profile.grub)
    }

    #[test]
    fn the_live_iso_ships_the_grub_module_when_it_builds() {
        let s = Scratch::new("grub");
        let mut profile = Profile::default();
        s.put("work/juanitos-dom0.txz", b"tarball");
        s.put("work/MANIFEST", b"manifest");
        s.put(&format!("work/{}", profile.iso_name()), b"iso9660");
        s.put(&format!("work/rootfs{}", dom0::LOADER_EFI), b"loader");
        s.put("repo/freebsd/grub/Makefile", b"MOD=jos_efi\n");
        // `make` is mocked: the module it would build.
        s.put("repo/freebsd/grub/jos_efi.mod", b"\x7fELF module");
        cached_images(&s, "work/images");
        let tarball = grub_tarball(&s, &mut profile);
        let m = MockRunner::new();
        let b = real_builder(&m, &profile, &s.0);
        b.iso_build().unwrap();

        let root = s.0.join("work/rootfs");
        let shipped = root.join(dom0::GRUB_MODULE_PATH.trim_start_matches('/'));
        assert_eq!(std::fs::read(&shipped).unwrap(), b"\x7fELF module");
        let calls = m.calls();
        let work = s.0.join("work");
        assert!(calls.contains(&format!(
            "tar -xf {} -C {} grub-2.04/include",
            unix(&tarball),
            unix(&work)
        )));
        assert!(calls.contains(&format!(
            "make -C {} GRUB={}",
            unix(&work.join("grub")),
            unix(&work.join("grub-2.04"))
        )));
        assert!(!calls.iter().any(|c| c.starts_with("fetch ")), "{calls:?}");

        // Headers extracted already: no second tar.
        s.put("work/grub-2.04/include/grub/dl.h", b"");
        let m = MockRunner::new();
        let b = real_builder(&m, &profile, &s.0);
        b.iso_build().unwrap();
        assert!(!m.calls().iter().any(|c| c.starts_with("tar ")));

        // A failed build, or no module out of it, does not stop the ISO.
        let without_module = |m: &MockRunner| {
            FsOps::new(false).remove_file(&shipped).unwrap();
            real_builder(m, &profile, &s.0).iso_build().unwrap();
            assert!(!shipped.exists());
        };
        without_module(&MockRunner::new().respond("make", &[], CmdOutput::failed(2, "cc: error")));
        std::fs::remove_file(s.0.join("repo/freebsd/grub/jos_efi.mod")).unwrap();
        without_module(&MockRunner::new());

        // A tarball that is not the profile's is refused.
        std::fs::write(&tarball, b"tampered").unwrap();
        let m = MockRunner::new();
        without_module(&m);
        assert!(!m.calls().iter().any(|c| c.starts_with("make ")));

        // A missing tarball is fetched (here nothing really is).
        std::fs::remove_file(&tarball).unwrap();
        let m = MockRunner::new();
        without_module(&m);
        assert!(m
            .calls()
            .iter()
            .any(|c| c.starts_with("fetch ") && c.ends_with(&profile.grub.url)));

        // No source in the tree: nothing to build, nothing fetched.
        std::fs::remove_dir_all(s.0.join("repo/freebsd/grub")).unwrap();
        let m = MockRunner::new();
        without_module(&m);
        assert!(!m.calls().iter().any(|c| c.starts_with("fetch ")));
    }

    #[test]
    fn the_direct_boot_is_offered_when_both_modules_are_built() {
        let s = Scratch::new("direct");
        let mut profile = Profile::default();
        s.put("work/juanitos-dom0.txz", b"tarball");
        s.put("work/MANIFEST", b"manifest");
        s.put(&format!("work/{}", profile.iso_name()), b"iso9660");
        s.put(&format!("work/rootfs{}", dom0::LOADER_EFI), b"loader");
        s.put("repo/freebsd/geom_ventoy/Makefile", b"KMOD=geom_ventoy\n");
        s.put("root/usr/src/sys/conf/kmod.mk", b"");
        s.put(
            "repo/freebsd/geom_ventoy/geom_ventoy.ko",
            &crate::ventoy::tests::fake_module(0x10000, 65536, true),
        );
        s.put("repo/freebsd/grub/Makefile", b"MOD=jos_efi\n");
        s.put("repo/freebsd/grub/jos_efi.mod", b"\x7fELF module");
        grub_tarball(&s, &mut profile);
        s.put("work/rootfs/boot/modules/jos_bootwatch.ko", b"\x7fELF");
        let m = MockRunner::new();
        let b = real_builder(&m, &profile, &s.0);
        let cfg = b.rootfs().join(ventoy::DIRECT_CFG.trim_start_matches('/'));
        let vcfg = s.0.join(format!("work/{}.vcfg", profile.iso_name()));
        let offered = || {
            b.iso_build().unwrap();
            assert_eq!(cfg.exists(), vcfg.exists());
            cfg.exists()
        };

        // Without the chain reader, geom_ventoy.ko could not find the ISO.
        assert!(!offered());

        let obj = b.chain_object_path();
        s.put(
            obj.strip_prefix(&s.0).unwrap().to_str().unwrap(),
            &crate::ventoy::tests::fake_object(&[crate::ventoy::CHAIN_ENTRY], &["panic"]),
        );
        assert!(offered());
        assert_eq!(
            std::fs::read_to_string(&cfg).unwrap(),
            ventoy::direct_cfg(&profile.label, true)
        );
        assert_eq!(std::fs::read_to_string(&vcfg).unwrap(), ventoy::vcfg());

        // Without GRUB's module, an earlier build's files go ...
        std::fs::remove_file(s.0.join("repo/freebsd/grub/jos_efi.mod")).unwrap();
        assert!(!offered());
        // ... or the ISO is not built.
        for stale in [&cfg, &vcfg] {
            std::fs::create_dir_all(stale.join("bob")).unwrap();
            assert!(b.iso_build().is_err());
            std::fs::remove_dir_all(stale).unwrap();
        }
    }

    #[test]
    fn kernel_sources_come_from_the_verified_src_set() {
        let s = Scratch::new("ksrc");
        let profile = Profile::default();
        let m = MockRunner::new();
        let b = real_builder(&m, &profile, &s.0);
        let src = s.put("work/dist/src.txz", b"sources");
        let entry = format!(
            "src.txz\t{}\t1\tsrc\t\"Source\"\toff\n",
            sha256_file(&src).unwrap()
        );
        s.put("work/dist/MANIFEST", entry.as_bytes());
        let sys = b.kernel_sources().unwrap();
        assert_eq!(sys, s.0.join("work/src/usr/src/sys"));
        assert_eq!(
            m.calls(),
            vec![format!(
                "tar -xf {} -C {} usr/src/sys",
                unix(&src),
                unix(&s.0.join("work/src"))
            )]
        );

        // Extracted already: no second tar.
        s.put("work/src/usr/src/sys/conf/kmod.mk", b"");
        let m = MockRunner::new();
        let b = real_builder(&m, &profile, &s.0);
        b.kernel_sources().unwrap();
        assert!(m.calls().is_empty());

        std::fs::write(&src, b"tampered").unwrap();
        assert!(b.kernel_sources().is_err());
        s.put("work/dist/MANIFEST", b"");
        let err = b.kernel_sources().unwrap_err();
        assert!(err.to_string().contains("src.txz not listed"), "{err}");

        // Missing set: MANIFEST and src.txz are downloaded (here they
        // fail, as nothing is really fetched).
        std::fs::remove_dir_all(s.0.join("work/dist")).unwrap();
        let m = MockRunner::new();
        let b = real_builder(&m, &profile, &s.0);
        assert!(b.kernel_sources().is_err());
        let calls = m.calls();
        assert!(calls[0].ends_with("/15.1-RELEASE/MANIFEST"), "{calls:?}");
        assert!(calls[1].ends_with("/15.1-RELEASE/src.txz"), "{calls:?}");
    }

    #[test]
    fn iso_build_makes_a_hybrid_usb_image() {
        let s = Scratch::new("hybrid");
        let profile = Profile::default();
        let etdump = "et_platform=default;et_system=i386;et_lba=1044;et_sectors=4\n\
                      et_platform=efi;et_system=i386;et_lba=20;et_sectors=16384\n";
        let m = MockRunner::new().respond("etdump", &[], CmdOutput::ok(etdump));
        let b = real_builder(&m, &profile, &s.0);
        s.put("work/juanitos-dom0.txz", b"tarball");
        s.put("work/MANIFEST", b"manifest");
        for f in [
            dom0::LOADER_EFI,
            dom0::LOADER_IA32_EFI,
            dom0::JOS_HV_EFI,
            dom0::PMBR,
        ]
        .into_iter()
        .chain(dom0::MAC_FILES.map(|(src, _)| src))
        {
            s.put(&format!("work/rootfs{f}"), b"x");
        }
        s.put("work/rootfs/boot/cdboot", b"x");
        s.put("work/rootfs/boot/isoboot", b"x");
        let iso = s.put(&format!("work/{}", profile.iso_name()), &[0u8; 4096]);
        b.iso_build().unwrap();

        assert!(s.0.join("work/efiboot").join(dom0::ESP_IA32).is_file());
        // The hypervisor kernel rides along where jos-boot's entry loads it.
        assert!(s.0.join("work/efiboot").join(dom0::ESP_HV).is_file());
        let rootfs = s.0.join("work/rootfs");
        for f in [
            dom0::ESP_DEFAULT,
            dom0::ESP_IA32,
            dom0::ESP_LOADER,
            dom0::ESP_HV,
        ] {
            assert!(f.starts_with("EFI/"), "{f}");
            assert!(rootfs.join(f).is_file(), "{f}");
        }
        assert!(!rootfs.join("EFI/EFI").exists());
        // The Mac Startup Manager's entry is on the ESP only.
        let esp = s.0.join("work/efiboot");
        assert!(esp.join(dom0::ESP_MAC_BOOT).is_file());
        for (_, dst) in dom0::MAC_FILES {
            assert!(esp.join(dst).is_file(), "{dst}");
            assert!(!rootfs.join(dst).exists(), "{dst}");
        }
        assert!(!rootfs.join("System").exists());
        let calls = m.calls();
        let cd = calls.iter().position(|c| c.contains("cd9660")).unwrap();
        assert!(calls[cd].contains("cdboot"));
        let mkimg = calls.iter().position(|c| c.starts_with("mkimg")).unwrap();
        let w = s.0.join("work");
        // The ISO grows by 32 KiB for the backup GPT, which goes there.
        assert_eq!(
            calls[mkimg - 1],
            format!("truncate -s 36864 {}", unix(&iso))
        );
        assert_eq!(
            calls[mkimg],
            format!(
                "mkimg -s gpt --capacity 36864 -b {r}/boot/pmbr -p freebsd-boot:={r}/boot/isoboot \
                 -p efi::8388608:40960 -o {w}/hybrid.img",
                r = unix(&w.join("rootfs")),
                w = unix(&w)
            )
        );
        assert!(cd < mkimg);
        assert_eq!(
            calls[mkimg + 1..mkimg + 3],
            [
                format!(
                    "dd if={}/hybrid.img of={} bs=32k count=1 conv=notrunc",
                    unix(&w),
                    unix(&iso)
                ),
                format!(
                    "dd if={}/hybrid.img of={} bs=512 skip=8 seek=8 count=64 conv=notrunc",
                    unix(&w),
                    unix(&iso)
                )
            ]
        );

        // makefs that wrote no EFI entry is an error, not a silent CD-only ISO.
        let m = MockRunner::new();
        let b = real_builder(&m, &profile, &s.0);
        let err = b.iso_build().unwrap_err().to_string();
        assert!(err.contains("no EFI El Torito entry"), "{err}");
    }

    #[test]
    fn etdump_and_mkimg_arguments() {
        assert_eq!(
            etdump_efi_entry("et_platform=efi;et_system=i386;et_lba=20;et_sectors=4096\n"),
            Some((20, 4096))
        );
        assert_eq!(
            etdump_efi_entry("et_platform=default;et_lba=1;et_sectors=4\n"),
            None
        );
        assert_eq!(
            etdump_efi_entry("et_platform=efi;et_lba=x;et_sectors=4\n"),
            None
        );
        assert_eq!(etdump_efi_entry(""), None);
        for broken in [
            "et_system=i386;et_lba=1;et_sectors=4",
            "et_platform=efi;et_sectors=4",
            "et_platform=efi;et_lba=1",
            "et_platform=efi;et_lba=1;et_sectors=x",
        ] {
            assert_eq!(etdump_efi_entry(broken), None, "{broken}");
        }
        let uefi_only = hybrid_args(
            Path::new("/r/boot/pmbr"),
            None,
            (20, 4096),
            1 << 20,
            Path::new("/w/h.img"),
        )
        .join(" ");
        assert_eq!(
            uefi_only,
            "-s gpt --capacity 1048576 -b /r/boot/pmbr -p efi::2097152:40960 -o /w/h.img"
        );
    }

    #[test]
    fn cargo_home_falls_back_on_home() {
        let home =
            |c: Option<&str>, h: Option<&str>| cargo_home(c.map(Into::into), h.map(Into::into));
        assert_eq!(home(Some("/c"), Some("/h")), Some(PathBuf::from("/c")));
        assert_eq!(home(None, Some("/h")), Some(PathBuf::from("/h/.cargo")));
        assert_eq!(home(None, None), None);
    }

    /// Every host command of a whole dry-run build fails once, in turn: a
    /// required one stops the build with its error, a best-effort one
    /// (UEFI builds, the kernel-target object, optional packages, kernel
    /// modules, the release stamp's `git` and `rustc`, cleanup) does not.
    #[test]
    fn every_failing_command_stops_the_build_or_is_best_effort() {
        let s = Scratch::new("walk");
        for name in [
            VENTOY_MODULE,
            dom0::BOOTWATCH_MODULE,
            dom0::VMSVGA_MODULE,
            dom0::EFIFB_MODULE,
            GRUB_DIR,
        ] {
            s.put(&format!("repo/freebsd/{name}/Makefile"), b"");
        }
        let profile = Profile::default();
        let (_, optional) = profile.package_sets();
        let build = |m: &MockRunner| {
            Builder {
                fs: FsOps::new(true),
                ..real_builder(m, &profile, &s.0)
            }
            .all()
        };
        let best_effort = |call: &str| {
            call.contains(UEFI_TARGET)
                || call.contains(KERNEL_TARGET)
                || [
                    "umount ", "kldxref ", "git ", "rustc ", "make ", "fetch ", "tar -xf ",
                ]
                .iter()
                .any(|p| call.starts_with(p))
                || optional
                    .iter()
                    .any(|o| call.ends_with(&format!(" install -y {o}")))
        };
        let clean = MockRunner::new();
        build(&clean).unwrap();
        for (n, call) in clean.calls().iter().enumerate() {
            let m = MockRunner::new().fail_call(n);
            match build(&m) {
                Ok(()) => assert!(best_effort(call), "{call}: failure ignored"),
                Err(e) => assert!(format!("{e:#}").contains("mock failure"), "{call}: {e:#}"),
            }
        }
    }

    /// Files and empty directories under `dir`, relative to it, each with
    /// whether it is a directory. A missing `dir` is empty.
    fn tree(dir: &Path) -> std::collections::BTreeMap<PathBuf, bool> {
        let mut out = std::collections::BTreeMap::new();
        let mut stack = vec![PathBuf::new()];
        while let Some(rel) = stack.pop() {
            let entries: Vec<PathBuf> = std::fs::read_dir(dir.join(&rel))
                .into_iter()
                .flatten()
                .map(|e| rel.join(e.unwrap().file_name()))
                .collect();
            if entries.is_empty() {
                out.insert(rel, true);
            }
            for e in entries {
                if dir.join(&e).is_dir() {
                    stack.push(e);
                } else {
                    out.insert(e, false);
                }
            }
        }
        out
    }

    /// Run `step` on what `setup` prepares in `dir`, then once more for
    /// every file and empty directory it created there, with something in
    /// the way: a directory where it writes a file, a file where it makes a
    /// directory. Returns the paths whose obstacle the step got past.
    fn obstacles(
        dir: &Path,
        setup: &dyn Fn(),
        step: &dyn Fn() -> anyhow::Result<()>,
    ) -> Vec<PathBuf> {
        let reset = || {
            let _ = std::fs::remove_dir_all(dir);
            setup();
        };
        reset();
        let before = tree(dir);
        step().unwrap();
        let created: Vec<(PathBuf, bool)> = tree(dir)
            .into_iter()
            .filter(|(p, _)| !before.contains_key(p))
            .collect();
        assert!(!created.is_empty());
        let mut passed = Vec::new();
        for (rel, is_dir) in created {
            reset();
            let p = dir.join(&rel);
            if is_dir {
                std::fs::create_dir_all(p.parent().unwrap()).unwrap();
                std::fs::write(&p, b"").unwrap();
            } else {
                std::fs::create_dir_all(&p).unwrap();
            }
            if step().is_ok() {
                passed.push(rel);
            }
        }
        passed
    }

    #[test]
    fn installing_juanitos_stops_at_anything_in_its_way() {
        let s = Scratch::new("in-the-way");
        let profile = Profile {
            source: Source {
                include: false,
                vendor: false,
            },
            ..Profile::default()
        };
        for bin in dom0::BINARIES {
            s.put(&format!("bins/{bin}"), b"elf");
        }
        s.put("repo/freebsd/jos_bootwatch/Makefile", b"");
        s.put("repo/freebsd/jos_bootwatch/jos_bootwatch.ko", b"\x7fELF");
        s.put("root/usr/src/sys/conf/kmod.mk", b"");
        let m = MockRunner::new();
        let b = Builder {
            firewall_image: Some(s.put("fw.img", b"fw")),
            boot_efi: Some(s.put("boot.efi", b"efi")),
            hv_efi: Some(s.put("hv.efi", b"hv")),
            ..real_builder(&m, &profile, &s.0)
        };
        let obj = b.chain_object_path();
        s.put(obj.strip_prefix(&s.0).unwrap().to_str().unwrap(), b"obj");
        b.install_juanitos().unwrap();
        // Kept for stage 2.
        let kept = b
            .rootfs()
            .join(dom0::VENTOY_CHAIN_OBJ.trim_start_matches('/'));
        assert_eq!(std::fs::read(kept).unwrap(), b"obj");
        // The Mac Startup Manager's artwork, for the ISO and the installer.
        for (src, _) in dom0::MAC_FILES {
            assert!(b.rootfs().join(&src[1..]).is_file(), "{src}");
        }
        let passed = obstacles(&b.rootfs(), &|| {}, &|| b.install_juanitos());
        // Only the boot watch is best effort.
        assert_eq!(
            passed,
            [
                PathBuf::from("boot/loader.conf.d/jos_bootwatch.conf"),
                PathBuf::from("boot/modules/jos_bootwatch.ko"),
            ]
        );
    }

    #[test]
    fn installing_packages_stops_at_anything_in_its_way() {
        let s = Scratch::new("pkg-in-the-way");
        let mut profile = Profile::default();
        profile.packages.repo = "latest".into();
        profile.packages.local_repo = Some("cosmic".into());
        s.put("repo/cosmic/packagesite.pkg", b"catalogue");
        s.put("root/etc/resolv.conf", b"nameserver 192.0.2.1\n");
        let m = MockRunner::new();
        let b = real_builder(&m, &profile, &s.0);
        let passed = obstacles(&b.rootfs(), &|| {}, &|| b.install_packages());
        assert_eq!(passed, Vec::<PathBuf>::new());
        assert!(m
            .calls()
            .contains(&format!("umount {}/dev", unix(&b.rootfs()))));
    }

    #[test]
    fn building_the_iso_stops_at_anything_in_its_way() {
        let s = Scratch::new("iso-in-the-way");
        let mut profile = Profile::default();
        s.put("repo/freebsd/geom_ventoy/Makefile", b"");
        s.put(
            "repo/freebsd/geom_ventoy/geom_ventoy.ko",
            &crate::ventoy::tests::fake_module(0x10000, 65536, true),
        );
        s.put("root/usr/src/sys/conf/kmod.mk", b"");
        s.put("repo/freebsd/grub/Makefile", b"");
        s.put("repo/freebsd/grub/jos_efi.mod", b"\x7fELF");
        let tarball = grub_tarball(&s, &mut profile);
        let grub = std::fs::read(&tarball).unwrap();
        let m = MockRunner::new();
        let b = real_builder(&m, &profile, &s.0);
        // With the chain reader: the direct boot's files are written too.
        let obj = b.chain_object_path();
        s.put(
            obj.strip_prefix(&s.0).unwrap().to_str().unwrap(),
            &crate::ventoy::tests::fake_object(&[crate::ventoy::CHAIN_ENTRY], &["panic"]),
        );
        let setup = || {
            s.put("work/juanitos-dom0.txz", b"tarball");
            s.put("work/MANIFEST", b"manifest");
            s.put(&format!("work/rootfs{}", dom0::LOADER_EFI), b"loader");
            s.put(&format!("work/{}", profile.iso_name()), b"iso9660");
            std::fs::create_dir_all(tarball.parent().unwrap()).unwrap();
            std::fs::write(&tarball, &grub).unwrap();
            cached_images(&s, "work/images");
        };
        let passed = obstacles(&b.work, &setup, &|| b.iso_build());
        // The ESP and the module builds start from an empty directory, and
        // geom_ventoy, the GRUB module and the template images are best
        // effort.
        let passed: Vec<String> = passed.iter().map(|p| unix(p)).collect();
        let image = template::find("fbsd15-net").unwrap().image_file();
        let images = "rootfs/usr/local/share/juanitos/dist/images";
        assert_eq!(
            passed,
            [
                "efiboot/EFI/BOOT/BOOTX64.EFI".to_string(),
                "efiboot/EFI/FREEBSD/LOADER.EFI".to_string(),
                "geom_ventoy/Makefile".to_string(),
                "geom_ventoy/geom_ventoy.ko".to_string(),
                "grub/Makefile".to_string(),
                "grub/jos_efi.mod".to_string(),
                "rootfs/boot/grub/x86_64-efi/jos_efi.mod".to_string(),
                "rootfs/boot/kernel/geom_ventoy.ko".to_string(),
                format!("{images}/{image}"),
                format!("{images}/fbsd15-dev.checksums"),
                format!("{images}/fbsd15-net.checksums"),
            ]
        );
    }

    /// What the obstacle walk cannot reach: steps that start by removing
    /// their output, and inputs that are missing or unreadable.
    #[cfg(unix)]
    #[test]
    fn steps_report_what_blocks_them() {
        let s = Scratch::new("blocked");
        let profile = Profile::default();
        let m = MockRunner::new();
        let b = real_builder(&m, &profile, &s.0);
        let fails = |step: &dyn Fn() -> anyhow::Result<()>| {
            assert!(step().is_err());
            std::fs::remove_dir_all(&b.work).unwrap();
        };

        // fetch: no directory for the sets; the MANIFEST was not fetched.
        s.put("work/dist", b"");
        fails(&|| b.fetch());
        s.put("work/dist/base.txz", b"base");
        fails(&|| b.fetch());

        // The firewall image: its scratch directory, an unreadable input.
        let efi = b.uefi_release_dir().join("jos-firewall.efi");
        s.put("work/fwimg", b"");
        std::fs::create_dir_all(efi.parent().unwrap()).unwrap();
        std::fs::write(&efi, b"efi").unwrap();
        fails(&|| b.firewall_image_build());
        set_mode(&efi, 0o000);
        let unreadable = b.firewall_image_build();
        set_mode(&efi, 0o644);
        assert!(unreadable.is_err());

        // The root: a file where it goes, or where its parent goes.
        s.put("work/rootfs", b"");
        fails(&|| b.rootfs_build());
        s.put("work", b"");
        assert!(b.rootfs_build().is_err());
        std::fs::remove_file(&b.work).unwrap();

        // The source copy: its destination, its parent, the cargo config.
        s.put("repo/Cargo.toml", b"[workspace]\n");
        s.put("work/rootfs/usr/local/src/juanitos", b"");
        fails(&|| b.install_source());
        s.put("work/rootfs/usr/local/src", b"");
        fails(&|| b.install_source());
        std::fs::create_dir_all(s.0.join("repo/.cargo/config.toml")).unwrap();
        fails(&|| b.install_source());

        // pack: no tarball, a directory instead, nowhere for the MANIFEST.
        std::fs::create_dir_all(&b.work).unwrap();
        fails(&|| b.pack());
        std::fs::create_dir_all(b.tarball()).unwrap();
        fails(&|| b.pack());
        s.put("work/juanitos-dom0.txz", b"tarball");
        std::fs::create_dir_all(b.manifest()).unwrap();
        fails(&|| b.pack());

        // The ISO: its ESP directory, FreeBSD's loader, the image itself.
        let iso_inputs = || {
            s.put("work/juanitos-dom0.txz", b"tarball");
            s.put("work/MANIFEST", b"manifest");
        };
        iso_inputs();
        s.put(&format!("work/rootfs{}", dom0::LOADER_EFI), b"loader");
        s.put("work/efiboot", b"");
        fails(&|| b.iso_build());
        iso_inputs();
        fails(&|| b.iso_build());
        iso_inputs();
        s.put(&format!("work/rootfs{}", dom0::LOADER_EFI), b"loader");
        fails(&|| b.iso_build());
    }

    #[cfg(unix)]
    fn set_mode(p: &Path, mode: u32) {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(p, std::fs::Permissions::from_mode(mode)).unwrap();
    }

    #[test]
    fn kernel_modules_report_what_blocks_them() {
        let s = Scratch::new("kmod-blocked");
        let profile = Profile::default();
        let m = MockRunner::new();
        let b = real_builder(&m, &profile, &s.0);
        let src_entry = || {
            let src = s.put("work/dist/src.txz", b"sources");
            let entry = format!(
                "src.txz\t{}\t1\tsrc\t\"Source\"\toff\n",
                sha256_file(&src).unwrap()
            );
            s.put("work/dist/MANIFEST", entry.as_bytes());
        };

        // Kernel sources: no directory for the set; a MANIFEST but no set
        // (nothing is really downloaded); nowhere to extract.
        s.put("work/dist", b"");
        assert!(b.kernel_sources().is_err());
        std::fs::remove_file(b.dist_dir()).unwrap();
        s.put("work/dist/MANIFEST", b"");
        assert!(b.kernel_sources().is_err());
        assert!(m.calls().last().unwrap().ends_with("/src.txz"));
        src_entry();
        s.put("work/src", b"");
        assert!(b.kernel_sources().is_err());
        std::fs::remove_dir_all(&b.work).unwrap();

        // A module: the sources fail, its build directory, its parent,
        // the module it should have produced.
        let name = dom0::BOOTWATCH_MODULE;
        s.put(&format!("repo/freebsd/{name}/Makefile"), b"");
        s.put("work/dist", b"");
        assert!(b.build_kmod(name, &[]).is_err());
        std::fs::remove_dir_all(&b.work).unwrap();
        s.put("root/usr/src/sys/conf/kmod.mk", b"");
        s.put(&format!("work/{name}"), b"");
        assert!(b.build_kmod(name, &[]).is_err());
        std::fs::remove_dir_all(&b.work).unwrap();
        s.put("work", b"");
        assert!(b.build_kmod(name, &[]).is_err());
        std::fs::remove_file(&b.work).unwrap();
        let err = b.build_kmod(name, &[]).unwrap_err();
        assert!(format!("{err:#}").contains("No such file"), "{err:#}");
    }

    #[test]
    fn the_grub_module_reports_what_blocks_it() {
        let s = Scratch::new("grub-blocked");
        let mut profile = Profile::default();
        s.put("repo/freebsd/grub/Makefile", b"");
        let m = MockRunner::new();

        // Nowhere for the tarball, nowhere to extract the headers.
        s.put("work/dist", b"");
        let b = real_builder(&m, &profile, &s.0);
        assert!(b.grub_module().is_err());
        std::fs::remove_dir_all(&b.work).unwrap();
        grub_tarball(&s, &mut profile);
        let b = real_builder(&m, &profile, &s.0);
        s.put("work/grub", b"");
        assert!(b.grub_module().is_err());
        std::fs::remove_dir_all(&b.work).unwrap();
        s.put("work", b"");
        assert!(b.grub_module().is_err());
        std::fs::remove_file(&b.work).unwrap();
    }

    #[test]
    fn the_hybrid_boot_area_reports_what_blocks_it() {
        let s = Scratch::new("hybrid-blocked");
        let profile = Profile::default();
        let m = MockRunner::new().respond(
            "etdump",
            &[],
            CmdOutput::ok("et_platform=efi;et_system=i386;et_lba=20;et_sectors=4\n"),
        );
        let b = real_builder(&m, &profile, &s.0);
        let root = b.rootfs();
        s.put(&format!("work/rootfs{}", dom0::PMBR), b"pmbr");
        let iso = b.iso();
        // The ISO makefs should have written is not there.
        assert!(b.make_hybrid(&root, &iso, false).is_err());
        // Something left where the boot area is staged.
        s.put(&format!("work/{}", profile.iso_name()), b"iso9660");
        std::fs::create_dir_all(s.0.join("work/hybrid.img")).unwrap();
        assert!(b.make_hybrid(&root, &iso, false).is_err());
    }

    #[test]
    fn a_dom0_rebuilding_itself_is_the_next_stage() {
        let s = Scratch::new("stage");
        let profile = Profile::default();
        let m = MockRunner::new()
            .respond("git", &[], CmdOutput::ok("f826e4e\n"))
            .respond(
                "rustc",
                &["-V"],
                CmdOutput::ok("rustc 1.99.0 (b940084d7 2026-09-28)\n"),
            );
        let b = real_builder(&m, &profile, &s.0);
        let first = b.release_info();
        assert_eq!((first.built_on.as_str(), first.stage), ("freebsd", 1));
        assert_eq!(first.git_rev.as_deref(), Some("f826e4e"));
        assert_eq!(
            first.rustc.as_deref(),
            Some("rustc 1.99.0 (b940084d7 2026-09-28)")
        );

        s.put(
            &format!("root/{}", dom0::RELEASE_INFO_PATH.trim_start_matches('/')),
            first.to_toml().unwrap().as_bytes(),
        );
        let second = b.release_info();
        assert_eq!((second.built_on.as_str(), second.stage), ("juanitos", 2));

        // Not a git checkout (a release tarball): no revision recorded.
        let m =
            MockRunner::new().respond("git", &[], CmdOutput::failed(128, "not a git repository"));
        let b = real_builder(&m, &profile, &s.0);
        let info = b.release_info();
        assert_eq!(info.git_rev, None);
        // The mock's rustc printed nothing.
        assert_eq!(info.rustc, None);
    }
}
