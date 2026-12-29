//! Unified host runtime dependency reconciliation shared by `denia update`
//! (`__reconcile-managed-dependencies`) and `denia setup`.
//!
//! Ensures every runtime dependency Denia expects — OS runtime packages
//! (`age`, `git`, `runc`, `acl`, `iproute2`, `curl`, `ca-certificates`),
//! pinned SOPS, pinned BuildKit (`buildctl`/`buildkitd` + `buildkit.service`),
//! required system accounts/groups/directories, and Denia-managed Zot — is
//! installed and active before `denia.service` restarts, while leaving healthy
//! existing installations and running workload directory permissions untouched.

use std::collections::BTreeSet;
use std::fs;
use std::io::{Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use anyhow::{Context, anyhow, bail};
use flate2::read::GzDecoder;
use sha2::{Digest, Sha256};
use tar::Archive;

use super::{provision, systemd, zot};

pub const SOPS_VERSION: &str = "3.13.1";
pub const SOPS_BIN: &str = "/usr/local/bin/sops";
const SOPS_AMD64_SHA256: &str = "620a9d7e3352ababeca6908cea24a6e8b14ce89a448ddbd3f94f1ef3398f470a";
const SOPS_ARM64_SHA256: &str = "19576fb1734dbf8fb77eda0cf0f3a2218f99bf4d33b814318e5e10d6babb9820";

pub const BUILDKIT_VERSION: &str = "0.30.0";
pub const BUILDCTL_BIN: &str = "/usr/local/bin/buildctl";
pub const BUILDKITD_BIN: &str = "/usr/local/bin/buildkitd";
const BUILDKIT_AMD64_SHA256: &str =
    "2da148c50540409988c837e62b72176e4a9ad7855548a2dd6ea1cd0c0d2d360d";
const BUILDKIT_ARM64_SHA256: &str =
    "d0c9601e49f441dcc5c6493c884275a5470dcc9c188c96573c4dd503f2fde97d";

const BUILDKIT_SERVICE: &str = "buildkit.service";
const BUILDKIT_UNIT_PATH: &str = "/etc/systemd/system/buildkit.service";
const BUILDKIT_DROPIN_PATH: &str = "/etc/systemd/system/buildkit.service.d/99-denia.conf";
const BUILDKIT_ACTIVE_TIMEOUT: Duration = Duration::from_secs(30);
const HTTP_TIMEOUT: Duration = Duration::from_secs(120);
const MAX_DOWNLOAD_BYTES: u64 = 256 * 1024 * 1024;
const STANDARD_SEARCH_DIRS: &[&str] = &[
    "/usr/local/sbin",
    "/usr/local/bin",
    "/usr/sbin",
    "/usr/bin",
    "/sbin",
    "/bin",
];
const CA_BUNDLE_CANDIDATES: &[&str] = &[
    "/etc/ssl/certs/ca-certificates.crt",
    "/etc/pki/tls/certs/ca-bundle.crt",
    "/etc/ssl/cert.pem",
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PkgManager {
    Apt,
    Dnf,
    Pacman,
    Zypper,
}

#[derive(Clone, Copy, Debug)]
struct SystemDep {
    binary: &'static str,
    apt: &'static str,
    dnf: &'static str,
    pacman: &'static str,
    zypper: &'static str,
}

impl SystemDep {
    fn package_name(self, mgr: PkgManager) -> &'static str {
        match mgr {
            PkgManager::Apt => self.apt,
            PkgManager::Dnf => self.dnf,
            PkgManager::Pacman => self.pacman,
            PkgManager::Zypper => self.zypper,
        }
    }
}

const REQUIRED_SYSTEM_DEPS: &[SystemDep] = &[
    SystemDep {
        binary: "age",
        apt: "age",
        dnf: "age",
        pacman: "age",
        zypper: "age",
    },
    SystemDep {
        binary: "git",
        apt: "git",
        dnf: "git",
        pacman: "git",
        zypper: "git",
    },
    SystemDep {
        binary: "runc",
        apt: "runc",
        dnf: "runc",
        pacman: "runc",
        zypper: "runc",
    },
    SystemDep {
        binary: "setfacl",
        apt: "acl",
        dnf: "acl",
        pacman: "acl",
        zypper: "acl",
    },
    SystemDep {
        binary: "ss",
        apt: "iproute2",
        dnf: "iproute",
        pacman: "iproute2",
        zypper: "iproute2",
    },
    SystemDep {
        binary: "curl",
        apt: "curl",
        dnf: "curl",
        pacman: "curl",
        zypper: "curl",
    },
];

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PinnedArtifact {
    pub version: &'static str,
    pub url: String,
    pub sha256: &'static str,
}

pub fn sops_release_for_arch(arch: &str) -> anyhow::Result<PinnedArtifact> {
    let (asset_arch, sha256) = match arch {
        "x86_64" | "amd64" => ("amd64", SOPS_AMD64_SHA256),
        "aarch64" | "arm64" => ("arm64", SOPS_ARM64_SHA256),
        other => bail!("unsupported architecture for sops: {other}"),
    };
    Ok(PinnedArtifact {
        version: SOPS_VERSION,
        url: format!(
            "https://github.com/getsops/sops/releases/download/v{SOPS_VERSION}/sops-v{SOPS_VERSION}.linux.{asset_arch}"
        ),
        sha256,
    })
}

pub fn buildkit_release_for_arch(arch: &str) -> anyhow::Result<PinnedArtifact> {
    let (asset_arch, sha256) = match arch {
        "x86_64" | "amd64" => ("amd64", BUILDKIT_AMD64_SHA256),
        "aarch64" | "arm64" => ("arm64", BUILDKIT_ARM64_SHA256),
        other => bail!("unsupported architecture for buildkit: {other}"),
    };
    Ok(PinnedArtifact {
        version: BUILDKIT_VERSION,
        url: format!(
            "https://github.com/moby/buildkit/releases/download/v{BUILDKIT_VERSION}/buildkit-v{BUILDKIT_VERSION}.linux-{asset_arch}.tar.gz"
        ),
        sha256,
    })
}

#[derive(Clone, Debug)]
struct ManagedPaths {
    sops_bin: PathBuf,
    buildctl_bin: PathBuf,
    buildkitd_bin: PathBuf,
    buildkit_unit: PathBuf,
    buildkit_dropin: PathBuf,
}

impl Default for ManagedPaths {
    fn default() -> Self {
        Self {
            sops_bin: PathBuf::from(SOPS_BIN),
            buildctl_bin: PathBuf::from(BUILDCTL_BIN),
            buildkitd_bin: PathBuf::from(BUILDKITD_BIN),
            buildkit_unit: PathBuf::from(BUILDKIT_UNIT_PATH),
            buildkit_dropin: PathBuf::from(BUILDKIT_DROPIN_PATH),
        }
    }
}

/// Reconcile every runtime dependency required by this Denia release during
/// `denia update` (invoked via `__reconcile-managed-dependencies`).
///
/// Runs before `denia.service` restarts so an existing running Denia service
/// is never switched onto a release whose host dependencies are missing.
pub fn reconcile_for_update() -> anyhow::Result<()> {
    let sops = sops_release_for_arch(std::env::consts::ARCH)?;
    let buildkit = buildkit_release_for_arch(std::env::consts::ARCH)?;
    reconcile_for_update_with(&ManagedPaths::default(), &sops, &buildkit, &RealDepsHost)
}

/// Ensure host OS runtime packages and pinned host tool binaries (`sops`,
/// `buildctl`, `buildkitd`) are present. Called by `denia setup` before
/// configuring Zot and BuildKit units so installs via `get.sh` do not miss
/// tools previously only installed by `install.sh`.
pub fn ensure_runtime_binaries_and_packages() -> anyhow::Result<()> {
    let sops = sops_release_for_arch(std::env::consts::ARCH)?;
    let buildkit = buildkit_release_for_arch(std::env::consts::ARCH)?;
    let paths = ManagedPaths::default();
    let host = RealDepsHost;
    ensure_system_packages(&host)?;
    ensure_sops_binary(&paths, &sops, &host)?;
    ensure_buildkit_binaries(&paths, &buildkit, &host)?;
    Ok(())
}

trait DepsHost {
    fn which(&self, bin: &str) -> Option<PathBuf>;
    fn ca_bundle_present(&self) -> bool;
    fn detect_pkg_manager(&self) -> Option<PkgManager>;
    fn install_packages(&self, mgr: PkgManager, packages: &[String]) -> anyhow::Result<()>;
    fn download(&self, url: &str, destination: &Path) -> anyhow::Result<()>;
    fn ensure_accounts_and_dirs(&self) -> anyhow::Result<()>;
    fn daemon_reload(&self) -> anyhow::Result<()>;
    fn is_active(&self, unit: &str) -> bool;
    fn is_enabled(&self, unit: &str) -> bool;
    fn enable_now(&self, unit: &str) -> anyhow::Result<()>;
    fn restart(&self, unit: &str) -> anyhow::Result<()>;
    fn wait_active(&self, unit: &str) -> anyhow::Result<()>;
    fn reconcile_zot(&self) -> anyhow::Result<()>;
}

struct RealDepsHost;

impl DepsHost for RealDepsHost {
    fn which(&self, bin: &str) -> Option<PathBuf> {
        find_in_path(bin)
    }

    fn ca_bundle_present(&self) -> bool {
        CA_BUNDLE_CANDIDATES.iter().any(|p| Path::new(p).is_file())
    }

    fn detect_pkg_manager(&self) -> Option<PkgManager> {
        if self.which("apt-get").is_some() {
            Some(PkgManager::Apt)
        } else if self.which("dnf").is_some() {
            Some(PkgManager::Dnf)
        } else if self.which("pacman").is_some() {
            Some(PkgManager::Pacman)
        } else if self.which("zypper").is_some() {
            Some(PkgManager::Zypper)
        } else {
            None
        }
    }

    fn install_packages(&self, mgr: PkgManager, packages: &[String]) -> anyhow::Result<()> {
        if packages.is_empty() {
            return Ok(());
        }
        let pkg_args: Vec<&str> = packages.iter().map(String::as_str).collect();
        match mgr {
            PkgManager::Apt => {
                run_cmd(
                    "apt-get",
                    &["update", "-y"],
                    &[("DEBIAN_FRONTEND", "noninteractive")],
                )?;
                let mut args = vec!["install", "-y"];
                args.extend(pkg_args);
                run_cmd("apt-get", &args, &[("DEBIAN_FRONTEND", "noninteractive")])
            }
            PkgManager::Dnf => {
                let mut args = vec!["install", "-y"];
                args.extend(pkg_args);
                run_cmd("dnf", &args, &[])
            }
            PkgManager::Pacman => {
                let mut args = vec!["-Sy", "--noconfirm"];
                args.extend(pkg_args);
                run_cmd("pacman", &args, &[])
            }
            PkgManager::Zypper => {
                run_cmd("zypper", &["--non-interactive", "refresh"], &[])?;
                let mut args = vec!["--non-interactive", "install", "-y"];
                args.extend(pkg_args);
                run_cmd("zypper", &args, &[])
            }
        }
    }

    fn download(&self, url: &str, destination: &Path) -> anyhow::Result<()> {
        download_to_file(url, destination)
    }

    fn ensure_accounts_and_dirs(&self) -> anyhow::Result<()> {
        provision::ensure_group("denia")?;
        provision::ensure_user("denia", "denia", "/var/lib/denia")?;
        provision::ensure_group("buildkit")?;
        provision::ensure_user_in_group("denia", "buildkit")?;
        ensure_missing_data_dirs()?;
        if !Path::new("/sys/fs/cgroup/denia").exists()
            && Path::new("/sys/fs/cgroup/cgroup.controllers").exists()
        {
            provision::ensure_cgroup_root()?;
        }
        Ok(())
    }

    fn daemon_reload(&self) -> anyhow::Result<()> {
        systemd::daemon_reload()
    }

    fn is_active(&self, unit: &str) -> bool {
        systemd::is_active(unit)
    }

    fn is_enabled(&self, unit: &str) -> bool {
        systemd::is_enabled(unit)
    }

    fn enable_now(&self, unit: &str) -> anyhow::Result<()> {
        systemd::enable_now(unit)
    }

    fn restart(&self, unit: &str) -> anyhow::Result<()> {
        systemd::restart(unit)
    }

    fn wait_active(&self, unit: &str) -> anyhow::Result<()> {
        systemd::wait_active(unit, BUILDKIT_ACTIVE_TIMEOUT)
    }

    fn reconcile_zot(&self) -> anyhow::Result<()> {
        zot::reconcile_managed_install()
    }
}

fn reconcile_for_update_with(
    paths: &ManagedPaths,
    sops: &PinnedArtifact,
    buildkit: &PinnedArtifact,
    host: &dyn DepsHost,
) -> anyhow::Result<()> {
    ensure_system_packages(host).context("ensuring required OS runtime packages")?;
    host.ensure_accounts_and_dirs()
        .context("ensuring denia/buildkit accounts and runtime directories")?;
    ensure_sops_binary(paths, sops, host).context("ensuring sops binary")?;
    reconcile_buildkit(paths, buildkit, host).context("reconciling BuildKit")?;
    host.reconcile_zot()
        .context("reconciling Denia-managed Zot")?;
    Ok(())
}

fn ensure_system_packages(host: &dyn DepsHost) -> anyhow::Result<()> {
    let missing_bins: Vec<SystemDep> = REQUIRED_SYSTEM_DEPS
        .iter()
        .copied()
        .filter(|dep| host.which(dep.binary).is_none())
        .collect();
    let missing_ca = !host.ca_bundle_present();

    if missing_bins.is_empty() && !missing_ca {
        return Ok(());
    }

    let mgr = host.detect_pkg_manager().ok_or_else(|| {
        let mut names: Vec<&str> = missing_bins.iter().map(|d| d.binary).collect();
        if missing_ca {
            names.push("ca-certificates");
        }
        anyhow!(
            "missing required runtime dependencies ({}) and no supported package manager (apt-get/dnf/pacman/zypper) was found",
            names.join(", ")
        )
    })?;

    let mut pkgs = BTreeSet::new();
    for dep in &missing_bins {
        pkgs.insert(dep.package_name(mgr).to_string());
    }
    if missing_ca {
        pkgs.insert("ca-certificates".to_string());
    }
    let packages: Vec<String> = pkgs.into_iter().collect();
    println!(
        "==> installing missing runtime packages: {}",
        packages.join(", ")
    );
    host.install_packages(mgr, &packages)?;

    let still_missing: Vec<&str> = REQUIRED_SYSTEM_DEPS
        .iter()
        .filter(|dep| host.which(dep.binary).is_none())
        .map(|dep| dep.binary)
        .collect();
    if !still_missing.is_empty() {
        bail!(
            "runtime dependencies still missing after package installation: {}",
            still_missing.join(", ")
        );
    }
    if !host.ca_bundle_present() {
        bail!("CA certificate bundle is still missing after installing ca-certificates");
    }
    Ok(())
}

fn ensure_sops_binary(
    paths: &ManagedPaths,
    release: &PinnedArtifact,
    host: &dyn DepsHost,
) -> anyhow::Result<bool> {
    if is_executable(&paths.sops_bin) || host.which("sops").is_some() {
        return Ok(false);
    }
    let parent = paths
        .sops_bin
        .parent()
        .ok_or_else(|| anyhow!("sops path has no parent"))?;
    fs::create_dir_all(parent)?;
    let staged = tempfile::Builder::new()
        .prefix(".sops.new.")
        .tempfile_in(parent)
        .with_context(|| format!("staging sops in {}", parent.display()))?;
    let staged_path = staged.into_temp_path();

    println!(
        "==> installing sops {} to {}",
        release.version,
        paths.sops_bin.display()
    );
    host.download(&release.url, &staged_path)?;
    verify_file_sha256(&staged_path, release.sha256, "sops")?;
    fs::set_permissions(&staged_path, fs::Permissions::from_mode(0o755))?;
    staged_path
        .persist(&paths.sops_bin)
        .map_err(|e| anyhow!("installing {}: {}", paths.sops_bin.display(), e.error))?;
    Ok(true)
}

fn ensure_buildkit_binaries(
    paths: &ManagedPaths,
    release: &PinnedArtifact,
    host: &dyn DepsHost,
) -> anyhow::Result<bool> {
    if is_executable(&paths.buildctl_bin) && is_executable(&paths.buildkitd_bin) {
        return Ok(false);
    }

    let buildctl_parent = paths
        .buildctl_bin
        .parent()
        .ok_or_else(|| anyhow!("buildctl path has no parent"))?;
    let buildkitd_parent = paths
        .buildkitd_bin
        .parent()
        .ok_or_else(|| anyhow!("buildkitd path has no parent"))?;
    fs::create_dir_all(buildctl_parent)?;
    fs::create_dir_all(buildkitd_parent)?;

    let archive_tmp = tempfile::Builder::new()
        .prefix(".buildkit.tar.gz.")
        .tempfile_in(buildkitd_parent)
        .with_context(|| format!("staging buildkit archive in {}", buildkitd_parent.display()))?;
    let archive_path = archive_tmp.into_temp_path();

    println!(
        "==> installing buildkit {} ({}, {})",
        release.version,
        paths.buildctl_bin.display(),
        paths.buildkitd_bin.display()
    );
    host.download(&release.url, &archive_path)?;
    verify_file_sha256(&archive_path, release.sha256, "buildkit")?;

    let mut staged_buildctl = tempfile::Builder::new()
        .prefix(".buildctl.new.")
        .tempfile_in(buildctl_parent)?;
    let mut staged_buildkitd = tempfile::Builder::new()
        .prefix(".buildkitd.new.")
        .tempfile_in(buildkitd_parent)?;

    extract_buildkit_binaries(
        &archive_path,
        staged_buildctl.as_file_mut(),
        staged_buildkitd.as_file_mut(),
    )?;

    staged_buildctl.as_file_mut().sync_all()?;
    staged_buildkitd.as_file_mut().sync_all()?;
    fs::set_permissions(staged_buildctl.path(), fs::Permissions::from_mode(0o755))?;
    fs::set_permissions(staged_buildkitd.path(), fs::Permissions::from_mode(0o755))?;

    staged_buildctl
        .into_temp_path()
        .persist(&paths.buildctl_bin)
        .map_err(|e| anyhow!("installing {}: {}", paths.buildctl_bin.display(), e.error))?;
    staged_buildkitd
        .into_temp_path()
        .persist(&paths.buildkitd_bin)
        .map_err(|e| anyhow!("installing {}: {}", paths.buildkitd_bin.display(), e.error))?;
    Ok(true)
}

fn extract_buildkit_binaries(
    archive_path: &Path,
    buildctl_out: &mut fs::File,
    buildkitd_out: &mut fs::File,
) -> anyhow::Result<()> {
    let file = fs::File::open(archive_path)
        .with_context(|| format!("opening buildkit archive {}", archive_path.display()))?;
    let decoder = GzDecoder::new(file);
    let mut archive = Archive::new(decoder);

    let mut found_buildctl = false;
    let mut found_buildkitd = false;

    for entry in archive.entries().context("reading buildkit tar entries")? {
        let entry = entry.context("reading buildkit tar entry")?;
        let raw_path = entry.path().context("reading tar entry path")?;
        let normalized = normalize_tar_entry_path(&raw_path);
        let target: Option<(&mut fs::File, &mut bool, &str)> = match normalized.as_deref() {
            Some("bin/buildctl") => Some((buildctl_out, &mut found_buildctl, "bin/buildctl")),
            Some("bin/buildkitd") => Some((buildkitd_out, &mut found_buildkitd, "bin/buildkitd")),
            _ => None,
        };
        let Some((dest, found, label)) = target else {
            continue;
        };
        if !entry.header().entry_type().is_file() {
            bail!("buildkit archive entry {label} is not a regular file");
        }
        let size = entry.header().size().context("reading tar entry size")?;
        if size > MAX_DOWNLOAD_BYTES {
            bail!("buildkit archive entry {label} exceeds maximum size ({size} bytes)");
        }
        let copied = std::io::copy(&mut entry.take(MAX_DOWNLOAD_BYTES + 1), dest)
            .with_context(|| format!("extracting {label} from buildkit archive"))?;
        if copied > MAX_DOWNLOAD_BYTES {
            bail!("buildkit archive entry {label} exceeded maximum size while extracting");
        }
        *found = true;
        if found_buildctl && found_buildkitd {
            break;
        }
    }

    if !found_buildctl {
        bail!("buildkit archive is missing bin/buildctl");
    }
    if !found_buildkitd {
        bail!("buildkit archive is missing bin/buildkitd");
    }
    Ok(())
}

fn normalize_tar_entry_path(path: &Path) -> Option<String> {
    let raw = path.to_str()?;
    let trimmed = raw.strip_prefix("./").unwrap_or(raw);
    Some(trimmed.to_string())
}

fn reconcile_buildkit(
    paths: &ManagedPaths,
    release: &PinnedArtifact,
    host: &dyn DepsHost,
) -> anyhow::Result<()> {
    let binaries_installed = ensure_buildkit_binaries(paths, release, host)?;

    let desired_unit = systemd::render_buildkit_unit();
    let desired_dropin = systemd::render_buildkit_override();
    let prev_unit = read_optional(&paths.buildkit_unit)?;
    let prev_dropin = read_optional(&paths.buildkit_dropin)?;

    let unit_changed = prev_unit.as_deref() != Some(desired_unit.as_bytes())
        || !has_mode(&paths.buildkit_unit, 0o644)?;
    let dropin_changed = prev_dropin.as_deref() != Some(desired_dropin.as_bytes())
        || !has_mode(&paths.buildkit_dropin, 0o644)?;
    let systemd_changed = unit_changed || dropin_changed;

    let was_active = host.is_active(BUILDKIT_SERVICE);
    let was_enabled = host.is_enabled(BUILDKIT_SERVICE);

    let mutation = (|| -> anyhow::Result<()> {
        if unit_changed {
            atomic_write_file(&paths.buildkit_unit, desired_unit.as_bytes(), 0o644)?;
        }
        if dropin_changed {
            atomic_write_file(&paths.buildkit_dropin, desired_dropin.as_bytes(), 0o644)?;
        }
        if systemd_changed {
            host.daemon_reload()?;
        }
        if !was_enabled || !was_active {
            host.enable_now(BUILDKIT_SERVICE)?;
        }
        if was_active && (binaries_installed || systemd_changed) {
            host.restart(BUILDKIT_SERVICE)?;
        }
        host.wait_active(BUILDKIT_SERVICE)?;
        Ok(())
    })();

    if let Err(error) = mutation {
        if systemd_changed {
            let _ = restore_optional_file(&paths.buildkit_unit, prev_unit.as_deref(), 0o644);
            let _ = restore_optional_file(&paths.buildkit_dropin, prev_dropin.as_deref(), 0o644);
            let _ = host.daemon_reload();
            if was_active {
                let _ = host.restart(BUILDKIT_SERVICE);
            }
        }
        return Err(error);
    }

    Ok(())
}

/// Create `/var/lib/denia` and its known subdirectories ONLY when absent so
/// existing directories keep their live runtime permissions (e.g. `0755`
/// user-namespace traversal on `/var/lib/denia`, `artifacts`, `runtime`).
fn ensure_missing_data_dirs() -> anyhow::Result<()> {
    let base = Path::new("/var/lib/denia");
    for sub in ["", "sqlite", "artifacts", "tls", "runtime", "logs"] {
        let p = if sub.is_empty() {
            base.to_path_buf()
        } else {
            base.join(sub)
        };
        if !p.exists() {
            provision::ensure_dir(&p, 0o700, "denia", "denia")?;
        }
    }
    Ok(())
}

fn find_in_path(bin: &str) -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH").unwrap_or_default();
    for dir in std::env::split_paths(&path_var) {
        let candidate = dir.join(bin);
        if is_executable(&candidate) {
            return Some(candidate);
        }
    }
    for dir in STANDARD_SEARCH_DIRS {
        let candidate = Path::new(dir).join(bin);
        if is_executable(&candidate) {
            return Some(candidate);
        }
    }
    None
}

fn is_executable(path: &Path) -> bool {
    fs::metadata(path)
        .map(|m| m.is_file() && (m.permissions().mode() & 0o111 != 0))
        .unwrap_or(false)
}

fn has_mode(path: &Path, expected: u32) -> anyhow::Result<bool> {
    match fs::metadata(path) {
        Ok(meta) => Ok((meta.permissions().mode() & 0o777) == expected),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e).with_context(|| format!("stat {}", path.display())),
    }
}

fn read_optional(path: &Path) -> anyhow::Result<Option<Vec<u8>>> {
    match fs::read(path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
    }
}

fn atomic_write_file(path: &Path, contents: &[u8], mode: u32) -> anyhow::Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| anyhow!("{} has no parent", path.display()))?;
    fs::create_dir_all(parent)?;
    let mut tmp = tempfile::Builder::new()
        .prefix(".denia.dep.")
        .tempfile_in(parent)?;
    tmp.as_file_mut().write_all(contents)?;
    tmp.as_file_mut().sync_all()?;
    fs::set_permissions(tmp.path(), fs::Permissions::from_mode(mode))?;
    tmp.into_temp_path()
        .persist(path)
        .map_err(|e| anyhow!("writing {}: {}", path.display(), e.error))?;
    Ok(())
}

fn restore_optional_file(path: &Path, previous: Option<&[u8]>, mode: u32) -> anyhow::Result<()> {
    match previous {
        Some(bytes) => atomic_write_file(path, bytes, mode),
        None => match fs::remove_file(path) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e.into()),
        },
    }
}

fn verify_file_sha256(path: &Path, expected_hex: &str, label: &str) -> anyhow::Result<()> {
    let mut file =
        fs::File::open(path).with_context(|| format!("opening {label} at {}", path.display()))?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    let actual = hex::encode(hasher.finalize());
    let expected = expected_hex.to_ascii_lowercase();
    if actual != expected {
        bail!("{label} sha256 mismatch: got {actual}, expected {expected}");
    }
    Ok(())
}

fn download_to_file(url: &str, destination: &Path) -> anyhow::Result<()> {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    rt.block_on(async {
        let client = reqwest::Client::builder()
            .user_agent(concat!("denia-deps/", env!("CARGO_PKG_VERSION")))
            .timeout(HTTP_TIMEOUT)
            .build()?;
        let mut resp = client
            .get(url)
            .send()
            .await
            .with_context(|| format!("GET {url}"))?;
        let status = resp.status();
        if !status.is_success() {
            bail!("download {url} returned {status}");
        }
        if let Some(len) = resp.content_length()
            && len > MAX_DOWNLOAD_BYTES
        {
            bail!("download {url} is too large ({len} bytes)");
        }
        let mut file = fs::File::create(destination)
            .with_context(|| format!("creating {}", destination.display()))?;
        let mut downloaded = 0u64;
        while let Some(chunk) = resp.chunk().await? {
            let chunk_len = u64::try_from(chunk.len()).context("chunk length overflow")?;
            downloaded = downloaded
                .checked_add(chunk_len)
                .ok_or_else(|| anyhow!("download {url} is too large"))?;
            if downloaded > MAX_DOWNLOAD_BYTES {
                bail!("download {url} is too large ({downloaded} bytes)");
            }
            file.write_all(&chunk)?;
        }
        file.sync_all()?;
        Ok(())
    })
}

fn run_cmd(bin: &str, args: &[&str], envs: &[(&str, &str)]) -> anyhow::Result<()> {
    let mut cmd = Command::new(bin);
    cmd.args(args).stdin(Stdio::null());
    for (k, v) in envs {
        cmd.env(k, v);
    }
    let status = cmd
        .status()
        .with_context(|| format!("executing {bin} {args:?}"))?;
    if !status.success() {
        bail!("{bin} {args:?} exited with {status}");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::Compression;
    use flate2::write::GzEncoder;
    use std::collections::HashMap;
    use std::sync::Mutex;

    fn sha256_hex(bytes: &[u8]) -> String {
        let mut h = Sha256::new();
        h.update(bytes);
        hex::encode(h.finalize())
    }

    fn make_buildkit_tarball(entries: &[(&str, &[u8])]) -> Vec<u8> {
        let mut gz = GzEncoder::new(Vec::new(), Compression::default());
        {
            let mut builder = tar::Builder::new(&mut gz);
            for (path, data) in entries {
                let mut header = tar::Header::new_gnu();
                header.set_size(data.len() as u64);
                header.set_mode(0o755);
                header.set_cksum();
                builder.append_data(&mut header, *path, *data).unwrap();
            }
            builder.finish().unwrap();
        }
        gz.finish().unwrap()
    }

    fn paths_in(root: &Path) -> ManagedPaths {
        ManagedPaths {
            sops_bin: root.join("bin/sops"),
            buildctl_bin: root.join("bin/buildctl"),
            buildkitd_bin: root.join("bin/buildkitd"),
            buildkit_unit: root.join("systemd/buildkit.service"),
            buildkit_dropin: root.join("systemd/buildkit.service.d/99-denia.conf"),
        }
    }

    struct FakeDepsHost {
        bins: Mutex<BTreeSet<String>>,
        ca_present: Mutex<bool>,
        pkg_mgr: Option<PkgManager>,
        install_fills_missing: bool,
        downloads: HashMap<String, Vec<u8>>,
        events: Mutex<Vec<String>>,
        active: Mutex<BTreeSet<String>>,
        enabled: Mutex<BTreeSet<String>>,
        fail_wait_active: bool,
        fail_zot: bool,
    }

    impl FakeDepsHost {
        fn healthy() -> Self {
            let bins = REQUIRED_SYSTEM_DEPS
                .iter()
                .map(|d| d.binary.to_string())
                .collect();
            Self {
                bins: Mutex::new(bins),
                ca_present: Mutex::new(true),
                pkg_mgr: Some(PkgManager::Apt),
                install_fills_missing: true,
                downloads: HashMap::new(),
                events: Mutex::new(Vec::new()),
                active: Mutex::new(BTreeSet::from([BUILDKIT_SERVICE.to_string()])),
                enabled: Mutex::new(BTreeSet::from([BUILDKIT_SERVICE.to_string()])),
                fail_wait_active: false,
                fail_zot: false,
            }
        }

        fn events(&self) -> Vec<String> {
            self.events.lock().unwrap().clone()
        }
    }

    impl DepsHost for FakeDepsHost {
        fn which(&self, bin: &str) -> Option<PathBuf> {
            self.bins
                .lock()
                .unwrap()
                .contains(bin)
                .then(|| PathBuf::from(format!("/usr/bin/{bin}")))
        }

        fn ca_bundle_present(&self) -> bool {
            *self.ca_present.lock().unwrap()
        }

        fn detect_pkg_manager(&self) -> Option<PkgManager> {
            self.pkg_mgr
        }

        fn install_packages(&self, mgr: PkgManager, packages: &[String]) -> anyhow::Result<()> {
            self.events
                .lock()
                .unwrap()
                .push(format!("install-pkgs:{mgr:?}:{}", packages.join(",")));
            if self.install_fills_missing {
                let mut bins = self.bins.lock().unwrap();
                for dep in REQUIRED_SYSTEM_DEPS {
                    if packages.iter().any(|p| p == dep.package_name(mgr)) {
                        bins.insert(dep.binary.to_string());
                    }
                }
                if packages.iter().any(|p| p == "ca-certificates") {
                    *self.ca_present.lock().unwrap() = true;
                }
            }
            Ok(())
        }

        fn download(&self, url: &str, destination: &Path) -> anyhow::Result<()> {
            self.events.lock().unwrap().push(format!("download:{url}"));
            let bytes = self
                .downloads
                .get(url)
                .ok_or_else(|| anyhow!("unexpected download url {url}"))?;
            fs::write(destination, bytes)?;
            Ok(())
        }

        fn ensure_accounts_and_dirs(&self) -> anyhow::Result<()> {
            self.events.lock().unwrap().push("accounts-and-dirs".into());
            Ok(())
        }

        fn daemon_reload(&self) -> anyhow::Result<()> {
            self.events.lock().unwrap().push("daemon-reload".into());
            Ok(())
        }

        fn is_active(&self, unit: &str) -> bool {
            self.active.lock().unwrap().contains(unit)
        }

        fn is_enabled(&self, unit: &str) -> bool {
            self.enabled.lock().unwrap().contains(unit)
        }

        fn enable_now(&self, unit: &str) -> anyhow::Result<()> {
            self.events
                .lock()
                .unwrap()
                .push(format!("enable-now:{unit}"));
            self.enabled.lock().unwrap().insert(unit.to_string());
            self.active.lock().unwrap().insert(unit.to_string());
            Ok(())
        }

        fn restart(&self, unit: &str) -> anyhow::Result<()> {
            self.events.lock().unwrap().push(format!("restart:{unit}"));
            self.active.lock().unwrap().insert(unit.to_string());
            Ok(())
        }

        fn wait_active(&self, unit: &str) -> anyhow::Result<()> {
            self.events
                .lock()
                .unwrap()
                .push(format!("wait-active:{unit}"));
            if self.fail_wait_active {
                bail!("{unit} failed to become active");
            }
            Ok(())
        }

        fn reconcile_zot(&self) -> anyhow::Result<()> {
            self.events.lock().unwrap().push("reconcile-zot".into());
            if self.fail_zot {
                bail!("zot failed");
            }
            Ok(())
        }
    }

    fn write_exec(path: &Path, bytes: &[u8]) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, bytes).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
    }

    fn leak_str(s: String) -> &'static str {
        Box::leak(s.into_boxed_str())
    }

    #[test]
    fn pinned_release_metadata_covers_supported_architectures() {
        let sops_amd64 = sops_release_for_arch("x86_64").unwrap();
        let sops_arm64 = sops_release_for_arch("aarch64").unwrap();
        assert_eq!(sops_amd64.sha256, SOPS_AMD64_SHA256);
        assert_eq!(sops_arm64.sha256, SOPS_ARM64_SHA256);
        assert!(sops_amd64.url.ends_with("sops-v3.13.1.linux.amd64"));
        assert!(sops_arm64.url.ends_with("sops-v3.13.1.linux.arm64"));
        assert!(sops_release_for_arch("riscv64").is_err());

        let bk_amd64 = buildkit_release_for_arch("x86_64").unwrap();
        let bk_arm64 = buildkit_release_for_arch("aarch64").unwrap();
        assert_eq!(bk_amd64.sha256, BUILDKIT_AMD64_SHA256);
        assert_eq!(bk_arm64.sha256, BUILDKIT_ARM64_SHA256);
        assert!(
            bk_amd64
                .url
                .ends_with("buildkit-v0.30.0.linux-amd64.tar.gz")
        );
        assert!(
            bk_arm64
                .url
                .ends_with("buildkit-v0.30.0.linux-arm64.tar.gz")
        );
        assert!(buildkit_release_for_arch("ppc64le").is_err());
    }

    #[test]
    fn healthy_existing_host_skips_downloads_package_install_and_buildkit_restart() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = paths_in(tmp.path());
        write_exec(&paths.sops_bin, b"existing-sops");
        write_exec(&paths.buildctl_bin, b"existing-buildctl");
        write_exec(&paths.buildkitd_bin, b"existing-buildkitd");
        atomic_write_file(
            &paths.buildkit_unit,
            systemd::render_buildkit_unit().as_bytes(),
            0o644,
        )
        .unwrap();
        atomic_write_file(
            &paths.buildkit_dropin,
            systemd::render_buildkit_override().as_bytes(),
            0o644,
        )
        .unwrap();

        let host = FakeDepsHost::healthy();
        let sops = sops_release_for_arch("x86_64").unwrap();
        let buildkit = buildkit_release_for_arch("x86_64").unwrap();

        reconcile_for_update_with(&paths, &sops, &buildkit, &host).unwrap();

        assert_eq!(
            host.events(),
            vec![
                "accounts-and-dirs",
                "wait-active:buildkit.service",
                "reconcile-zot",
            ]
        );
    }

    #[test]
    fn installs_only_missing_os_packages_then_sops_buildkit_and_zot_in_order() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = paths_in(tmp.path());
        let sops_bytes = b"sops-binary";
        let bk_tar = make_buildkit_tarball(&[
            ("bin/buildctl", b"buildctl-bin"),
            ("bin/buildkitd", b"buildkitd-bin"),
            ("README.md", b"ignored"),
        ]);

        let sops_rel = PinnedArtifact {
            version: SOPS_VERSION,
            url: "https://example.test/sops".into(),
            sha256: leak_str(sha256_hex(sops_bytes)),
        };
        let bk_rel = PinnedArtifact {
            version: BUILDKIT_VERSION,
            url: "https://example.test/buildkit.tar.gz".into(),
            sha256: leak_str(sha256_hex(&bk_tar)),
        };

        let mut host = FakeDepsHost::healthy();
        host.bins.lock().unwrap().remove("runc");
        host.bins.lock().unwrap().remove("ss");
        *host.ca_present.lock().unwrap() = false;
        host.pkg_mgr = Some(PkgManager::Dnf);
        host.active.lock().unwrap().clear();
        host.enabled.lock().unwrap().clear();
        host.downloads
            .insert(sops_rel.url.clone(), sops_bytes.to_vec());
        host.downloads.insert(bk_rel.url.clone(), bk_tar);

        reconcile_for_update_with(&paths, &sops_rel, &bk_rel, &host).unwrap();

        assert_eq!(fs::read(&paths.sops_bin).unwrap(), sops_bytes);
        assert_eq!(fs::read(&paths.buildctl_bin).unwrap(), b"buildctl-bin");
        assert_eq!(fs::read(&paths.buildkitd_bin).unwrap(), b"buildkitd-bin");
        assert!(paths.buildkit_unit.exists());
        assert!(paths.buildkit_dropin.exists());

        assert_eq!(
            host.events(),
            vec![
                "install-pkgs:Dnf:ca-certificates,iproute,runc",
                "accounts-and-dirs",
                "download:https://example.test/sops",
                "download:https://example.test/buildkit.tar.gz",
                "daemon-reload",
                "enable-now:buildkit.service",
                "wait-active:buildkit.service",
                "reconcile-zot",
            ]
        );
    }

    #[test]
    fn sha256_mismatch_rejects_sops_and_buildkit_before_installing() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = paths_in(tmp.path());

        let mut host = FakeDepsHost::healthy();
        let sops_rel = PinnedArtifact {
            version: SOPS_VERSION,
            url: "https://example.test/sops".into(),
            sha256: "0000000000000000000000000000000000000000000000000000000000000000",
        };
        host.downloads
            .insert(sops_rel.url.clone(), b"tampered".to_vec());
        let err = ensure_sops_binary(&paths, &sops_rel, &host).unwrap_err();
        assert!(err.to_string().contains("sha256 mismatch"), "{err}");
        assert!(!paths.sops_bin.exists());

        let bk_rel = PinnedArtifact {
            version: BUILDKIT_VERSION,
            url: "https://example.test/bk.tar.gz".into(),
            sha256: "0000000000000000000000000000000000000000000000000000000000000000",
        };
        host.downloads
            .insert(bk_rel.url.clone(), b"not-even-gzip".to_vec());
        let err = ensure_buildkit_binaries(&paths, &bk_rel, &host).unwrap_err();
        assert!(err.to_string().contains("sha256 mismatch"), "{err}");
        assert!(!paths.buildctl_bin.exists());
        assert!(!paths.buildkitd_bin.exists());
    }

    #[test]
    fn buildkit_activation_failure_restores_previous_unit_files() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = paths_in(tmp.path());
        write_exec(&paths.buildctl_bin, b"buildctl");
        write_exec(&paths.buildkitd_bin, b"buildkitd");
        atomic_write_file(&paths.buildkit_unit, b"prior-unit", 0o644).unwrap();

        let mut host = FakeDepsHost::healthy();
        host.fail_wait_active = true;
        let bk_rel = buildkit_release_for_arch("x86_64").unwrap();

        let err = reconcile_buildkit(&paths, &bk_rel, &host).unwrap_err();
        assert!(err.to_string().contains("failed to become active"), "{err}");
        assert_eq!(fs::read(&paths.buildkit_unit).unwrap(), b"prior-unit");
        assert!(!paths.buildkit_dropin.exists());
        assert_eq!(
            host.events(),
            vec![
                "daemon-reload",
                "restart:buildkit.service",
                "wait-active:buildkit.service",
                "daemon-reload",
                "restart:buildkit.service",
            ]
        );
    }

    #[test]
    fn earlier_dependency_failure_stops_before_zot_reconciliation() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = paths_in(tmp.path());
        let mut host = FakeDepsHost::healthy();
        host.bins.lock().unwrap().remove("git");
        host.pkg_mgr = None;

        let sops = sops_release_for_arch("x86_64").unwrap();
        let buildkit = buildkit_release_for_arch("x86_64").unwrap();
        let err = reconcile_for_update_with(&paths, &sops, &buildkit, &host).unwrap_err();
        assert!(err.to_string().contains("OS runtime packages"), "{err}");
        assert!(!host.events().iter().any(|e| e == "reconcile-zot"));
    }

    #[test]
    fn missing_os_deps_without_supported_package_manager_fails_closed() {
        let mut host = FakeDepsHost::healthy();
        host.bins.lock().unwrap().remove("runc");
        host.pkg_mgr = None;

        let err = ensure_system_packages(&host).unwrap_err();
        assert!(err.to_string().contains("runc"), "{err}");
        assert!(
            err.to_string().contains("no supported package manager"),
            "{err}"
        );
    }

    #[test]
    fn buildkit_archive_missing_binary_fails_closed() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = paths_in(tmp.path());
        let incomplete_tar = make_buildkit_tarball(&[("bin/buildctl", b"only-one")]);
        let bk_rel = PinnedArtifact {
            version: BUILDKIT_VERSION,
            url: "https://example.test/incomplete.tar.gz".into(),
            sha256: leak_str(sha256_hex(&incomplete_tar)),
        };

        let mut host = FakeDepsHost::healthy();
        host.downloads.insert(bk_rel.url.clone(), incomplete_tar);

        let err = ensure_buildkit_binaries(&paths, &bk_rel, &host).unwrap_err();
        assert!(err.to_string().contains("missing bin/buildkitd"), "{err}");
        assert!(!paths.buildctl_bin.exists());
        assert!(!paths.buildkitd_bin.exists());
    }
}
