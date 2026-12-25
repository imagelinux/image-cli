use std::collections::{BTreeMap, BTreeSet};
use std::env;
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, Write};
use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

const FLASHER_MOUNT: &str = "/mnt/flasher";
const EXTENSIONS_DIR: &str = "/image/extensions";
const ACTIVE_EXT_FILE: &str = "/image/active-extensions.conf";
const RUN_EXT_DIR: &str = "/run/image/ext";
const MANIFEST_PATH: &str = "/etc/image-manifest.md";
const DEFAULT_REPO: &str = "imagelinux/image-root";
const DEFAULT_EXT_MIRROR: &str = "https://sourceforge.net/projects/imagelinux/files/extensions/";

fn main() {
    let args: Vec<String> = env::args().collect();
    if args.len() < 2 {
        print_help();
        std::process::exit(1);
    }

    let result = match args[1].as_str() {
        "create" => cmd_create(&args[2..]),
        "update" => cmd_update(&args[2..]),
        "fetch" => cmd_fetch(&args[2..]),
        "apply" => cmd_apply(&args[2..]),
        "unapply" => cmd_unapply(&args[2..]),
        "boot-mount" => cmd_boot_mount(),
        "save" => cmd_save(&args[2..]),
        "list" => cmd_list(),
        "status" => cmd_status(),
        "-h" | "--help" | "help" => {
            print_help();
            Ok(())
        }
        other => Err(format!("unknown subcommand '{}'. Run 'image help'.", other)),
    };

    if let Err(e) = result {
        eprintln!("\x1b[1;31m[image error]\x1b[0m {}", e);
        std::process::exit(1);
    }
}

fn print_help() {
    println!(
        "\x1b[1;36mImageLinux System Manager (image v0.1.0)\x1b[0m
Usage:
  image create [imagefile] [ver] [out]  Build and seal image-root.tar.zst from an Imagefile
  image save [dev] [size]               Save RAM workspace to an ext4 partition image (default: 4G)
  image update [tarball_or_url]         Download/extract into /mnt/flasher, diff .md and update
  image fetch <extension> [--apply]     Download an .img extension from SourceForge
  image apply <extension>               Enable an .img extension (switches libc on reboot)
  image unapply <extension>             Disable an .img extension
  image list                            List available and active extensions
  image status                          Show current OS version, active libc, and flasher state
  image boot-mount                      Mount active extensions during early boot"
    );
}

fn ensure_root() -> Result<(), String> {
    let uid = fs::metadata("/proc/self").map(|m| m.uid()).unwrap_or(1000);
    if uid != 0 {
        return Err("this command requires root privileges (use sudo or doas)".into());
    }
    Ok(())
}

fn cmd_create(args: &[String]) -> Result<(), String> {
    ensure_root()?;
    let imagefile = args
        .first()
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("Imagefile"));
    if !imagefile.exists() {
        return Err(format!(
            "Imagefile not found at '{}' (create one or pass its path)",
            imagefile.display()
        ));
    }
    let packages = parse_imagefile(&imagefile)?;
    if packages.is_empty() {
        return Err(format!(
            "Imagefile '{}' contains no packages",
            imagefile.display()
        ));
    }

    let version = args.get(1).cloned().unwrap_or_else(default_date_version);
    let out_dir = args
        .get(2)
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."));

    let build_dir = PathBuf::from("/tmp/imagelinux-create");
    let rootfs = build_dir.join("rootfs");
    if build_dir.exists() {
        fs::remove_dir_all(&build_dir).map_err(|e| e.to_string())?;
    }
    fs::create_dir_all(&rootfs).map_err(|e| e.to_string())?;

    let mirror = env::var("ALPINE_MIRROR")
        .unwrap_or_else(|_| "https://dl-cdn.alpinelinux.org/alpine".into());
    let branch = env::var("ALPINE_BRANCH").unwrap_or_else(|_| "v3.25".into());

    println!(
        "==> [1/5] Initializing Alpine base in {}...",
        rootfs.display()
    );
    fs::create_dir_all(rootfs.join("etc/apk")).map_err(|e| e.to_string())?;
    fs::write(
        rootfs.join("etc/apk/repositories"),
        format!(
            "{}/{}/main\n{}/{}/community\n",
            mirror, branch, mirror, branch
        ),
    )
    .map_err(|e| e.to_string())?;

    for dir in ["usr/bin", "usr/sbin", "usr/lib"] {
        fs::create_dir_all(rootfs.join(dir)).map_err(|e| e.to_string())?;
    }
    for (link, target) in [("bin", "usr/bin"), ("sbin", "usr/sbin"), ("lib", "usr/lib")] {
        symlink(target, rootfs.join(link)).map_err(|e| e.to_string())?;
    }

    let apk_bin = if Path::new("/usr/lib/buildSystem").exists() {
        "/usr/lib/buildSystem"
    } else {
        "apk"
    };

    let main_repo = format!("{}/{}/main", mirror, branch);
    let comm_repo = format!("{}/{}/community", mirror, branch);
    let mut apk_args: Vec<&str> = vec![
        "--root",
        rootfs.to_str().unwrap(),
        "--initdb",
        "--allow-untrusted",
        "--repository",
        &main_repo,
        "--repository",
        &comm_repo,
        "add",
    ];
    apk_args.extend(packages.iter().map(|s| s.as_str()));
    run_cmd(apk_bin, &apk_args)?;

    println!("==> [2/5] Generating /etc/image-manifest.md...");
    let pkg_out = Command::new(apk_bin)
        .args(["--root", rootfs.to_str().unwrap(), "info", "-v"])
        .output()
        .map_err(|e| format!("failed running {} info -v: {}", apk_bin, e))?;

    let mut manifest_lines = vec![format!("# ImageLinux {}", version), String::new()];
    let mut pkgs: Vec<String> = String::from_utf8_lossy(&pkg_out.stdout)
        .lines()
        .filter_map(parse_apk_pkg_ver)
        .collect();
    pkgs.sort();
    manifest_lines.extend(pkgs);

    for tool in ["image", "sqpkg", "vse", "xwm"] {
        let local_bin = Path::new("./bin").join(tool);
        if local_bin.exists() {
            let dest = rootfs.join("usr/bin").join(tool);
            fs::create_dir_all(dest.parent().unwrap()).map_err(|e| e.to_string())?;
            fs::copy(&local_bin, &dest).map_err(|e| e.to_string())?;
            fs::set_permissions(&dest, fs::Permissions::from_mode(0o755))
                .map_err(|e| e.to_string())?;
            manifest_lines.push(format!("{} = {}", tool, version));
        }
    }

    fs::write(
        rootfs.join("etc/image-manifest.md"),
        manifest_lines.join("\n") + "\n",
    )
    .map_err(|e| e.to_string())?;

    println!("==> [3/5] Configuring ImageLinux identity and directories...");
    fs::write(
        rootfs.join("etc/os-release"),
        format!(
            "NAME=\"ImageLinux\"\nID=imagelinux\nID_LIKE=alpine\nVERSION_ID={}\nPRETTY_NAME=\"ImageLinux {}\"\n",
            version, version
        ),
    )
    .map_err(|e| e.to_string())?;

    for dir in [
        "image/extensions",
        "run/image/ext",
        "mnt/flasher",
        "var/lib/image-db",
        "usr/lib",
    ] {
        fs::create_dir_all(rootfs.join(dir)).map_err(|e| e.to_string())?;
    }

    if let Some(base_dir) = imagefile.parent() {
        let overlay_dir = if base_dir.as_os_str().is_empty() {
            PathBuf::from("overlay")
        } else {
            base_dir.join("overlay")
        };
        if overlay_dir.is_dir() {
            println!("    Applying overlay from {}...", overlay_dir.display());
            let src = format!("{}/", overlay_dir.display());
            let dst = format!("{}/", rootfs.display());
            run_cmd("cp", &["-a", &src, &dst])?;
        }
    }

    println!("==> [4/5] Sealing package manager into /usr/lib/buildSystem...");
    let sbin_apk = rootfs.join("usr/sbin/apk");
    if sbin_apk.exists() {
        let sealed = rootfs.join("usr/lib/buildSystem");
        let real_apk = if let Ok(target) = fs::read_link(&sbin_apk) {
            let resolved = rootfs.join("usr/sbin").join(&target);
            let _ = fs::remove_file(&sbin_apk);
            resolved
        } else {
            sbin_apk
        };
        if real_apk.exists() {
            fs::rename(&real_apk, &sealed).map_err(|e| e.to_string())?;
            fs::set_permissions(&sealed, fs::Permissions::from_mode(0o700))
                .map_err(|e| e.to_string())?;
        }
    }
    let _ = fs::remove_file(rootfs.join("usr/bin/apk"));

    if rootfs.join("etc/apk").exists() {
        let _ = fs::rename(
            rootfs.join("etc/apk"),
            rootfs.join("var/lib/image-db/etc-apk"),
        );
    }
    if rootfs.join("lib/apk").exists() {
        let _ = fs::rename(
            rootfs.join("lib/apk"),
            rootfs.join("var/lib/image-db/lib-apk"),
        );
    }

    println!("==> [5/5] Packing .tar.zst release tarball...");
    fs::create_dir_all(&out_dir).map_err(|e| e.to_string())?;
    let out_tar = out_dir.join("image-root.tar.zst");
    let cmd_str = format!(
        "tar --numeric-owner -C '{}' -cf - . | zstd -T0 -19 -o '{}'",
        rootfs.display(),
        out_tar.display()
    );
    run_cmd("sh", &["-c", &cmd_str])?;
    let _ = fs::remove_dir_all(&build_dir);

    println!(
        "\x1b[1;32m[OK]\x1b[0m Image created at {}",
        out_tar.display()
    );
    Ok(())
}

fn cmd_update(args: &[String]) -> Result<(), String> {
    ensure_root()?;

    if !is_mountpoint(FLASHER_MOUNT) {
        return Err(format!(
            "ImageLinux Root Flasher (5 GB) partition is not mounted at {}",
            FLASHER_MOUNT
        ));
    }

    let flasher = Path::new(FLASHER_MOUNT);
    let stage_dir = flasher.join("stage");
    let tarball_path = flasher.join("rootfs.tar.zst");

    clean_flasher(flasher)?;
    fs::create_dir_all(&stage_dir).map_err(|e| e.to_string())?;

    if let Some(source) = args.first() {
        if source.starts_with("http://") || source.starts_with("https://") {
            println!("==> Downloading image from {}...", source);
            run_cmd(
                "curl",
                &["-fL", source, "-o", tarball_path.to_str().unwrap()],
            )?;
        } else {
            let src = Path::new(source);
            if !src.exists() {
                return Err(format!("file '{}' does not exist", source));
            }
            println!("==> Copying {} to {}...", src.display(), FLASHER_MOUNT);
            fs::copy(src, &tarball_path).map_err(|e| e.to_string())?;
        }
    } else {
        let repo = env::var("IMAGE_ROOT_REPO").unwrap_or_else(|_| DEFAULT_REPO.into());
        println!("==> Checking latest GitHub release ({})...", repo);
        let api_url = format!("https://github.com/{}/releases/latest", repo);
        let dl_cmd = format!(
            "curl -fsSL -H 'Accept: application/vnd.github+json' '{}' | grep -oE 'https://[^\"]+/image-root\\.tar\\.zst' | head -n1",
            api_url
        );
        let out = Command::new("sh")
            .args(["-c", &dl_cmd])
            .output()
            .map_err(|e| e.to_string())?;
        let url = String::from_utf8_lossy(&out.stdout).trim().to_string();
        if url.is_empty() {
            clean_flasher(flasher)?;
            return Err("no .tar.zst asset found in latest GitHub release".into());
        }
        println!("==> Downloading {}...", url);
        run_cmd("curl", &["-fL", &url, "-o", tarball_path.to_str().unwrap()])?;
    }

    println!(
        "==> Extracting into {} (zero RAM pressure)...",
        stage_dir.display()
    );
    let extract_cmd = format!(
        "zstd -dc '{}' | tar --numeric-owner -xpf - -C '{}'",
        tarball_path.display(),
        stage_dir.display()
    );
    if let Err(e) = run_cmd("sh", &["-c", &extract_cmd]) {
        clean_flasher(flasher)?;
        return Err(e);
    }
    let current_manifest = parse_manifest(Path::new(MANIFEST_PATH)).unwrap_or_default();
    let new_manifest_path = stage_dir.join("etc/image-manifest.md");
    if !new_manifest_path.exists() {
        clean_flasher(flasher)?;
        return Err("downloaded tarball does not contain /etc/image-manifest.md".into());
    }
    let new_manifest = parse_manifest(&new_manifest_path)?;
    let mut updated = Vec::new();
    let mut added = Vec::new();
    let mut removed = Vec::new();
    for (pkg, new_ver) in &new_manifest {
        match current_manifest.get(pkg) {
            Some(old_ver) if old_ver != new_ver => {
                updated.push(format!(
                    "  \x1b[33m[~]\x1b[0m {}: {} -> {}",
                    pkg, old_ver, new_ver
                ));
            }
            None => {
                added.push(format!("  \x1b[32m[+]\x1b[0m {} = {}", pkg, new_ver));
            }
            _ => {}
        }
    }
    for (pkg, old_ver) in &current_manifest {
        if !new_manifest.contains_key(pkg) {
            removed.push(format!("  \x1b[31m[-]\x1b[0m {} ({})", pkg, old_ver));
        }
    }
    if updated.is_empty() && added.is_empty() && removed.is_empty() {
        println!(
            "\x1b[1;32m[OK]\x1b[0m System is already up to date according to /etc/image-manifest.md."
        );
        clean_flasher(flasher)?;
        return Ok(());
    }
    println!("\n\x1b[1mManifest changes detected:\x1b[0m");
    for line in &updated {
        println!("{}", line);
    }
    for line in &added {
        println!("{}", line);
    }
    for line in &removed {
        println!("{}", line);
    }
    print!("\nProceed with system update? [y/N]: ");
    io::stdout().flush().unwrap();
    let mut answer = String::new();
    io::stdin()
        .read_line(&mut answer)
        .map_err(|e| e.to_string())?;
    if !matches!(answer.trim(), "y" | "Y") {
        println!("Update aborted. Cleaning {}...", FLASHER_MOUNT);
        clean_flasher(flasher)?;
        return Ok(());
    }
    println!("==> Syncing root filesystem atomically...");
    let stage_src = format!("{}/", stage_dir.display());
    let rsync_args = [
        "-aHAX",
        "--delay-updates",
        "--delete",
        "--exclude=/boot",
        "--exclude=/home",
        "--exclude=/root",
        "--exclude=/image",
        "--exclude=/mnt",
        "--exclude=/proc",
        "--exclude=/sys",
        "--exclude=/dev",
        "--exclude=/run",
        "--exclude=/tmp",
        "--exclude=/etc/fstab",
        "--exclude=/etc/passwd",
        "--exclude=/etc/shadow",
        "--exclude=/etc/group",
        "--exclude=/etc/gshadow",
        "--exclude=/etc/hostname",
        "--exclude=/etc/machine-id",
        "--exclude=/etc/network",
        &stage_src,
        "/",
    ];
    let sync_res = run_cmd("rsync", &rsync_args);
    clean_flasher(flasher)?;
    sync_res?;
    println!(
        "\x1b[1;32m[OK]\x1b[0m Update complete and {} cleaned.",
        FLASHER_MOUNT
    );
    Ok(())
}
fn clean_flasher(flasher: &Path) -> Result<(), String> {
    if let Ok(entries) = fs::read_dir(flasher) {
        for entry in entries.flatten() {
            let p = entry.path();
            if p.file_name().and_then(|n| n.to_str()) == Some("lost+found") {
                continue;
            }
            if p.is_dir() {
                fs::remove_dir_all(&p).map_err(|e| e.to_string())?;
            } else {
                fs::remove_file(&p).map_err(|e| e.to_string())?;
            }
        }
    }
    Ok(())
}

fn cmd_fetch(args: &[String]) -> Result<(), String> {
    ensure_root()?;
    let target = args.first().ok_or_else(|| {
        "specify an extension name or URL: image fetch <name> [--apply]".to_string()
    })?;
    let auto_apply = args.iter().skip(1).any(|a| a == "--apply");

    let (name, url) = if target.starts_with("http://") || target.starts_with("https://") {
        let fname = target
            .trim_end_matches("/download")
            .rsplit('/')
            .next()
            .unwrap_or("extension.img");
        let stem = fname.trim_end_matches(".img").to_string();
        (stem, target.clone())
    } else {
        let stem = target.trim_end_matches(".img").to_string();
        let mirror = env::var("IMAGE_EXT_MIRROR")
            .unwrap_or_else(|_| DEFAULT_EXT_MIRROR.trim_end_matches('/').to_string());
        let dl_url = format!("{}/{}.img/download", mirror, stem);
        (stem, dl_url)
    };

    fs::create_dir_all(EXTENSIONS_DIR).map_err(|e| e.to_string())?;
    let dest = Path::new(EXTENSIONS_DIR).join(format!("{}.img", name));
    let tmp_dest = Path::new(EXTENSIONS_DIR).join(format!(".{}.img.part", name));

    println!("==> Fetching extension '{}' from {}...", name, url);
    if let Err(e) = run_cmd("curl", &["-fL", &url, "-o", tmp_dest.to_str().unwrap()]) {
        let _ = fs::remove_file(&tmp_dest);
        return Err(format!("failed to fetch extension '{}': {}", name, e));
    }
    fs::rename(&tmp_dest, &dest).map_err(|e| e.to_string())?;
    println!(
        "[1;32m[OK][0m Extension '{}' saved to {}",
        name,
        dest.display()
    );

    if auto_apply {
        cmd_apply(&[name])?;
    }
    Ok(())
}

fn cmd_apply(args: &[String]) -> Result<(), String> {
    ensure_root()?;
    let name = args
        .first()
        .ok_or_else(|| "specify an extension name: image apply <extension>".to_string())?
        .trim_end_matches(".img");
    let img_path = Path::new(EXTENSIONS_DIR).join(format!("{}.img", name));
    if !img_path.exists() {
        return Err(format!("extension '{}' not found", img_path.display()));
    }
    fs::create_dir_all(EXTENSIONS_DIR).map_err(|e| e.to_string())?;
    let mut active = load_active_extensions();
    if name == "glibc" || name == "musl" {
        let other = if name == "glibc" { "musl" } else { "glibc" };
        if active.remove(other) {
            println!("==> Disabled '{}' extension.", other);
        }
        active.insert(name.to_string());
        save_active_extensions(&active)?;
        println!(
            "\x1b[1;33m[REBOOT REQUIRED]\x1b[0m Extension '{}' scheduled for next boot.",
            name
        );
        return Ok(());
    }
    active.insert(name.to_string());
    save_active_extensions(&active)?;
    mount_squashfs(name, &img_path)?;
    rebuild_overlays(&active)?;
    println!(
        "\x1b[1;32m[OK]\x1b[0m Extension '{}' applied and persisted.",
        name
    );
    Ok(())
}
fn cmd_unapply(args: &[String]) -> Result<(), String> {
    ensure_root()?;
    let name = args
        .first()
        .ok_or_else(|| "specify an extension name: image unapply <extension>".to_string())?
        .trim_end_matches(".img");
    let mut active = load_active_extensions();
    active.remove(name);
    save_active_extensions(&active)?;
    if name == "glibc" || name == "musl" {
        println!(
            "\x1b[1;33m[REBOOT REQUIRED]\x1b[0m Extension '{}' disabled; changes apply on reboot.",
            name
        );
        return Ok(());
    }
    let mnt = Path::new(RUN_EXT_DIR).join(name);
    rebuild_overlays(&active)?;
    if is_mountpoint(mnt.to_str().unwrap()) {
        let _ = run_cmd("umount", &["-l", mnt.to_str().unwrap()]);
    }
    let _ = fs::remove_dir_all(&mnt);
    println!("\x1b[1;32m[OK]\x1b[0m Extension '{}' unapplied.", name);
    Ok(())
}
fn cmd_boot_mount() -> Result<(), String> {
    ensure_root()?;
    let active = load_active_extensions();
    for ext in &active {
        let img = Path::new(EXTENSIONS_DIR).join(format!("{}.img", ext));
        if img.exists() {
            mount_squashfs(ext, &img)?;
        }
    }
    rebuild_overlays(&active)?;
    Ok(())
}
fn mount_squashfs(name: &str, img_path: &Path) -> Result<(), String> {
    let mnt = Path::new(RUN_EXT_DIR).join(name);
    fs::create_dir_all(&mnt).map_err(|e| e.to_string())?;
    if !is_mountpoint(mnt.to_str().unwrap()) {
        run_cmd(
            "mount",
            &[
                "-t",
                "squashfs",
                "-o",
                "loop,ro",
                img_path.to_str().unwrap(),
                mnt.to_str().unwrap(),
            ],
        )?;
    }
    Ok(())
}
fn rebuild_overlays(active: &BTreeSet<String>) -> Result<(), String> {
    for sub in ["usr", "opt", "etc"] {
        let target = format!("/{}", sub);
        if is_overlay_mount(&target) {
            let _ = run_cmd("umount", &["-l", &target]);
        }
    }
    for sub in ["usr", "opt", "etc"] {
        let target = Path::new("/").join(sub);
        if !target.is_dir() {
            continue;
        }
        let mut lowers: Vec<String> = active
            .iter()
            .map(|ext| Path::new(RUN_EXT_DIR).join(ext).join(sub))
            .filter(|p| p.is_dir())
            .map(|p| p.to_string_lossy().into_owned())
            .collect();
        if lowers.is_empty() {
            continue;
        }
        lowers.push(target.to_string_lossy().into_owned());
        let opts = format!("lowerdir={}", lowers.join(":"));
        let _ = run_cmd(
            "mount",
            &[
                "-t",
                "overlay",
                "overlay",
                "-o",
                &opts,
                target.to_str().unwrap(),
            ],
        );
    }
    let _ = Command::new("ldconfig").status();
    Ok(())
}
fn is_overlay_mount(target: &str) -> bool {
    fs::read_to_string("/proc/mounts")
        .unwrap_or_default()
        .lines()
        .any(|line| {
            let mut cols = line.split_whitespace();
            cols.next() == Some("overlay") && cols.next() == Some(target)
        })
}
// ============================================================================
// 4. STATUS & LIST
// ============================================================================
fn cmd_list() -> Result<(), String> {
    let active = load_active_extensions();
    println!("\x1b[1mExtensions in {}:\x1b[0m", EXTENSIONS_DIR);
    let entries = match fs::read_dir(EXTENSIONS_DIR) {
        Ok(e) => e,
        Err(_) => {
            println!("  (no extensions installed)");
            return Ok(());
        }
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|s| s.to_str()) == Some("img") {
            let stem = path.file_stem().unwrap().to_string_lossy();
            let mark = if active.contains(stem.as_ref()) {
                "\x1b[1;32m[ACTIVE]\x1b[0m"
            } else {
                "\x1b[90m[inactive]\x1b[0m"
            };
            println!("  {} {}", mark, stem);
        }
    }
    Ok(())
}
fn cmd_status() -> Result<(), String> {
    let header = fs::read_to_string(MANIFEST_PATH)
        .ok()
        .and_then(|s| {
            s.lines()
                .next()
                .map(|l| l.trim_start_matches("# ").to_string())
        })
        .unwrap_or_else(|| "ImageLinux (no manifest found)".into());
    let active = load_active_extensions();
    let libc = if Path::new("/usr/lib/ld-linux-x86-64.so.2").exists() {
        "glibc (active)"
    } else if active.contains("glibc") {
        "glibc (pending reboot)"
    } else if active.contains("musl") {
        "musl (dev/compat)"
    } else {
        "base (built-in musl)"
    };
    println!("System:       {}", header);
    println!("Active libc:  {}", libc);
    println!(
        "Root Flasher: {} ({})",
        FLASHER_MOUNT,
        if is_mountpoint(FLASHER_MOUNT) {
            "mounted and ready"
        } else {
            "NOT mounted"
        }
    );
    Ok(())
}
// ============================================================================
// Helpers
// ============================================================================
fn parse_apk_pkg_ver(line: &str) -> Option<String> {
    // Converts "bash-5.3.0-r0" -> "bash = 5.3.-r1"
    let parts: Vec<&str> = line.trim().rsplitn(3, '-').collect();
    if parts.len() == 3 {
        Some(format!("{} = {}-{}", parts[2], parts[1], parts[0]))
    } else {
        None
    }
}
fn parse_imagefile(path: &Path) -> Result<Vec<String>, String> {
    let content = fs::read_to_string(path)
        .map_err(|e| format!("failed to read {}: {}", path.display(), e))?;
    Ok(content
        .lines()
        .map(|l| l.split('#').next().unwrap_or("").trim())
        .filter(|l| !l.is_empty())
        .map(|l| l.to_string())
        .collect())
}

fn parse_manifest(path: &Path) -> Result<BTreeMap<String, String>, String> {
    let file = File::open(path).map_err(|e| format!("failed to open {}: {}", path.display(), e))?;
    let mut map = BTreeMap::new();
    for line in BufReader::new(file).lines().map_while(Result::ok) {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if let Some((k, v)) = trimmed.split_once('=') {
            map.insert(k.trim().to_string(), v.trim().to_string());
        }
    }
    Ok(map)
}
fn load_active_extensions() -> BTreeSet<String> {
    fs::read_to_string(ACTIVE_EXT_FILE)
        .unwrap_or_default()
        .lines()
        .map(|l| l.trim().to_string())
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .collect()
}
fn save_active_extensions(set: &BTreeSet<String>) -> Result<(), String> {
    fs::create_dir_all("/image").map_err(|e| e.to_string())?;
    let content = set.iter().cloned().collect::<Vec<_>>().join("\n") + "\n";
    fs::write(ACTIVE_EXT_FILE, content).map_err(|e| e.to_string())
}
fn is_mountpoint(target: &str) -> bool {
    fs::read_to_string("/proc/mounts")
        .unwrap_or_default()
        .lines()
        .any(|line| line.split_whitespace().nth(1) == Some(target))
}
fn run_cmd(bin: &str, args: &[&str]) -> Result<(), String> {
    let status = Command::new(bin)
        .args(args)
        .stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .status()
        .map_err(|e| format!("failed to execute '{}': {}", bin, e))?;
    if !status.success() {
        return Err(format!("'{}' exited with status {:?}", bin, status.code()));
    }
    Ok(())
}
fn default_date_version() -> String {
    let out = Command::new("date").arg("+%Y.%m.%d").output().ok();
    out.map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "2026.12.23".into())
}

fn cmd_save(args: &[String]) -> Result<(), String> {
    use std::fs;
    use std::path::Path;
    use std::process::Command;

    if unsafe { libc::geteuid() } != 0 {
        return Err("error: 'image save' must be run as root (use doas)".into());
    }

    if args.is_empty() {
        let _ = Command::new("sync").status();
        println!("[OK] Active session synced to disk.");
        return Ok(());
    }

    let part = &args[0];
    let size = args.get(1).map(|s| s.as_str()).unwrap_or("4G");

    if !Path::new(part).exists() {
        return Err(format!("error: block device '{}' does not exist", part));
    }

    let target_mnt = "/mnt/imagelinux-persist-target";
    let img_mnt = "/mnt/imagelinux-persist-img";
    let _ = fs::create_dir_all(target_mnt);
    let _ = fs::create_dir_all(img_mnt);

    let st = Command::new("mount")
        .args([part, target_mnt])
        .status()
        .map_err(|e| format!("failed to run mount: {}", e))?;
    if !st.success() {
        return Err(format!("failed to mount {} on {}", part, target_mnt));
    }

    let img_path = format!("{}/imagelinux-save.img", target_mnt);
    if !Path::new(&img_path).exists() {
        println!(
            "==> Creating persistent save image {} ({})...",
            img_path, size
        );
        let st_trunc = Command::new("truncate")
            .args(["-s", size, &img_path])
            .status()
            .map_err(|e| format!("failed to run truncate: {}", e))?;
        if !st_trunc.success() {
            let _ = Command::new("umount").arg(target_mnt).status();
            return Err("failed to allocate imagelinux-save.img".into());
        }

        let st_mkfs = Command::new("mkfs.ext4")
            .args(["-F", "-L", "IMAGELINUX_SAVE", &img_path])
            .status()
            .map_err(|e| format!("failed to run mkfs.ext4: {}", e))?;
        if !st_mkfs.success() {
            let _ = Command::new("umount").arg(target_mnt).status();
            return Err("failed to format imagelinux-save.img as ext4".into());
        }
    }

    let st_loop = Command::new("mount")
        .args(["-o", "loop", &img_path, img_mnt])
        .status()
        .map_err(|e| format!("failed to mount loop image: {}", e))?;
    if !st_loop.success() {
        let _ = Command::new("umount").arg(target_mnt).status();
        return Err("failed to loop-mount imagelinux-save.img".into());
    }

    let upper_dst = format!("{}/upper", img_mnt);
    let work_dst = format!("{}/work", img_mnt);
    let _ = fs::create_dir_all(&upper_dst);
    let _ = fs::create_dir_all(&work_dst);

    println!("==> Syncing current RAM workspace into {}...", img_path);
    if Path::new("/run/imagelinux/rw/upper").exists() {
        let _ = Command::new("cp")
            .args(["-a", "/run/imagelinux/rw/upper/.", &upper_dst])
            .status();
    } else if Path::new("/home/live").exists() {
        let home_dst = format!("{}/home/live", upper_dst);
        let _ = fs::create_dir_all(&home_dst);
        let _ = Command::new("cp")
            .args(["-a", "/home/live/.", &home_dst])
            .status();
    }

    let _ = Command::new("sync").status();
    let _ = Command::new("umount").arg(img_mnt).status();
    let _ = Command::new("umount").arg(target_mnt).status();

    println!(
        "[OK] Workspace saved to {}. It will auto-mount as /sysroot on next boot.",
        img_path
    );
    Ok(())
}
