# image-cli

**ImageLinux System Manager (`image`)** — A lightweight, zero-dependency system manager written in Rust for **ImageLinux** (*"A Linux distro that is atomic... or not?"*).

`image` manages the lifecycle of an Alpine-based root filesystem, handles zero-RAM-pressure atomic updates via a dedicated flasher partition, and mounts modular SquashFS (`.img`) extensions with live `overlayfs` and switchable `glibc` / `musl` runtimes.

---

## Commands

| Command | Description |
| :--- | :--- |
| `image create [imagefile] [ver] [out]` | Bootstraps a `usrmerge` Alpine rootfs declared from the Imagefile, writes `/etc/image-manifest.md`, seals `apk` into `/usr/lib/buildSystem`, and packs `image-root.tar.zst`. |
| `image update [tarball_or_url]` | Downloads or copies a release into `/mnt/flasher`, diffs `/etc/image-manifest.md`, and atomically syncs `/` via `rsync`. |
| `image fetch <extension> [--apply]` | Downloads a extension from `[SourceForge](https://sourceforge.net/projects/imagelinux/files/extensions/)` and places it on `/image/extensions` (`--apply` applies it instantly)
| `image apply <extension>` | Enables a SquashFS `.img` extension from `/image/extensions` (mounts live via `overlayfs`, or schedules reboot for `glibc`/`musl`). |
| `image unapply <extension>` | Disables and unmounts an active `.img` extension. |
| `image list` | Lists all available `.img` extensions and their active/inactive status. |
| `image status` | Shows current OS version, active `libc` mode, and `/mnt/flasher` mount status. |
| `image boot-mount` | Early-boot helper to mount persisted extensions listed in `/image/active-extensions.conf`. |

---

## Architecture Highlights

- **Sealed package manager**: During `image create`, `apk` is stripped from standard paths and sealed at `/usr/lib/buildSystem` (`0700`), leaving `/etc/image-manifest.md` as the single source of truth for installed packages to avoid users breaking the system.
- **Dedicated Flasher Staging (`/mnt/flasher`)**: Updates are extracted and staged on disk rather than `tmpfs`, avoiding RAM exhaustion on low-memory machines while preserving `/home`, `/root`, `/boot`, `/image`, and `/etc` identity files.
- **Exclusive `libc` switching**: `glibc.img` and `musl.img` are treated as mutually exclusive extensions, scheduling a clean runtime switch on reboot.

---

## Building

Requires a Rust toolchain (`cargo`) targeting Linux (`musl` or `glibc`):

```sh
cargo build --release
install -Dm755 target/release/image /usr/bin/image
```

### Runtime Dependencies

- **For `create`**: `apk` (or `/usr/lib/buildSystem`), `tar`, `zstd`
- **For `update`**: `curl`, `tar`, `zstd`, `rsync`
- **For `apply` / `boot-mount`**: `mount` (with `squashfs` + `overlay` kernel support), `ldconfig`

---

## Environment Variables

- `ALPINE_MIRROR`: Custom Alpine mirror URL (default: `https://cdn.alpinelinux.org`)
- `ALPINE_BRANCH`: Alpine release branch (default: `v3.25`)
- `IMAGE_ROOT_REPO`: GitHub repository for `image update` releases (default: `imagelinux/image-root`)
